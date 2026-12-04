mod agents;
mod chat;
mod projects;
mod rules_files;
mod runtime;
mod settings;
mod team;

pub use agents::*;
pub use chat::*;
pub use projects::*;
pub use rules_files::*;
pub use runtime::*;
pub use settings::*;
pub use team::*;

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::adapters::{AgentEvent, RunMode};
    use crate::cli_registry::CliInfo;
    use crate::error::AppError;
    use crate::rules;
    use crate::store::agents::{self, NewAgent};
    use crate::store::{messages, projects as store_projects, runs};
    use serde_json::{json, Value};
    fn setup() -> (AppState, tempfile::TempDir, String, String, crate::cli_registry::ResolvedCli) {
        let folder = tempfile::tempdir().unwrap(); let conn = crate::store::open_in_memory().unwrap();
        let first = store_projects::create(&conn, "甲", "", folder.path().to_str().unwrap()).unwrap();
        let second = store_projects::create(&conn, "乙", "", folder.path().to_str().unwrap()).unwrap();
        let input = NewAgent { name: "组长".into(), role: "开发".into(),
            persona: "## 定位\n开发\n## 职责\n测试\n## 边界\n不越界\n## 工作风格\n务实".into(), cli: "codex".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None };
        agents::create(&conn, &first.id, &input).unwrap(); agents::create(&conn, &second.id, &input).unwrap();
        let cli = crate::cli_registry::ResolvedCli { info: CliInfo { id: "codex".into(), label: "Codex".into(), installed: true,
            supported: true, path: Some("/bin/test".into()), version: None }, program: "/bin/test".into(), path_env: "/bin".into(), environment_source: crate::cli_registry::EnvironmentSource::Process };
        (AppState::new(conn, folder.path().into()).unwrap(), folder, first.id, second.id, cli)
    }
    fn outcome(status: &str) -> crate::runner::RunOutcome {
        crate::runner::RunOutcome { status: status.into(), session_id: Some("thread".into()), final_text: "最终正文".into(),
            partial_text: "部分正文".into(), usage: None, exit_code: Some(0), error: None, tool_seen: false, cleanup_complete: true, denial: None }
    }
    #[test]
    fn execution_permission_requires_idle_and_reaches_direct_and_team_adapters() {
        let (state, _folder, project_id, _, cli) = setup();
        // 隔离宿主机系统自动代理（如 CI 环境的 WPAD），避免与权限测试无关的环境差异干扰。
        crate::proxy::save(&state.db_lock().unwrap(), &crate::proxy::ProxySettings {
            mode: crate::proxy::ProxyMode::Direct, url: String::new(),
        }).unwrap();
        let agent = agents::list(&state.db_lock().unwrap(), &project_id).unwrap().remove(0);
        let mut input = NewAgent {
            name: agent.name.clone(), role: agent.role.clone(), persona: agent.persona.clone(),
            cli: agent.cli.clone(), model: None, is_leader: true, reasoning_effort: None,
            execution_permission: Some("read-only".into()),
        };
        let saved = state.update_member(&agent.id, &input).unwrap();
        assert_eq!(saved.execution_permission.as_deref(), Some("read-only"));
        let started = state.prepare_send(&project_id, "读取测试文件", &cli).unwrap();
        let command = runs::get(&state.db_lock().unwrap(), &started.run_id).unwrap().command;
        let args = serde_json::from_str::<Value>(&command).unwrap()["args"].clone();
        assert!(args.as_array().unwrap().iter().any(|arg| arg == "sandbox_mode=\"read-only\""));
        input.execution_permission = Some("danger-full-access".into());
        assert!(state.update_member(&agent.id, &input).is_err());
        state.finish_project(&started, outcome("ok")).unwrap();
        let saved = state.update_member(&agent.id, &input).unwrap();
        let args_for = |mode, elevated| {
            let request = crate::adapters::TurnRequest { mode, ..started.request.clone() };
            state.make_member_runtime_adapter(&cli, mode, None, &saved, elevated).unwrap().build_command(&request).args
        };
        assert!(args_for(RunMode::Discuss, true).contains(&"sandbox_mode=\"read-only\"".into()));
        assert!(args_for(RunMode::Execute, false).contains(&"sandbox_mode=\"danger-full-access\"".into()));
        state.db_lock().unwrap().execute("UPDATE projects SET status='waiting_user' WHERE id=?1", [&project_id]).unwrap();
        input.execution_permission = None;
        assert!(state.update_member(&agent.id, &input).unwrap_err().to_string().contains("项目空闲"));
    }

    #[test]
    fn persisted_run_and_ownership_precede_start_and_failures_roll_back_reservation() {
        let (state, _folder, first, second, cli) = setup();
        assert!(state.prepare_send(&first, "@不存在 内容", &cli).is_err());
        assert_eq!(messages::list(&state.db_lock().unwrap(), &first, None, 10).unwrap().len(), 0);
        let started = state.prepare_send(&first, "执行任务", &cli).unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(runs::get(&conn, &started.run_id).unwrap().status, "running");
        assert!(load_owners(&conn).unwrap().iter().any(|o| o.run_id == started.run_id && o.pid.is_none() && !o.cleanup_required));
        let history = messages::list(&conn, &first, None, 10).unwrap();
        assert_eq!(history.len(), 2); assert!(history[1].content.is_empty()); drop(conn);
        assert!(state.prepare_send(&first, "再次发送", &cli).is_err());
        assert!(state.prepare_send(&second, "同目录", &cli).is_err());
        assert!(!state.runtime_lock().unwrap().runs.contains_key(&second));
        state.mark_started(&first, &started.run_id, 123456).unwrap();
        let owner = load_owners(&state.db_lock().unwrap()).unwrap().pop().unwrap();
        assert_eq!(owner.pid, Some(123456)); assert!(!owner.nonce.is_empty());
        assert!(!serde_json::to_string(&owner).unwrap().contains("执行任务"));
        assert!(crate::store::instructions::active_instruction(&state.db_lock().unwrap(), &first).unwrap().is_none());
    }
    #[test]
    fn applying_team_outcome_failure_closes_run_and_allows_safe_retry() {
        let (state, _folder, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        let source = messages::insert(&conn, &project_id, "user", None, "instruction", "做一次校验").unwrap();
        let instruction = crate::store::instructions::insert_instruction(&conn, &project_id, source.id, "team", None, "triage").unwrap();
        let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        // 注入真正的落库错误，避免把协议校验失败误当成兜底路径。
        conn.execute_batch("CREATE TEMP TRIGGER reject_batch BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, '派工写入故障'); END;").unwrap();
        let mut result = outcome("ok");
        let fence = char::from(96).to_string().repeat(3);
        let action = json!({"action":"assign","decision":"校验","tasks":[{"to":"组长","title":"校验","detail":"补齐测试"}]}).to_string();
        result.final_text = ["准备派工。", &format!("{fence}imates"), &action, &fence].join(&char::from(10).to_string());
        assert!(apply_team_outcome(&conn, &turn.run_id, &result).is_err());
        let run = runs::get(&conn, &turn.run_id).unwrap();
        assert_eq!(run.status, "failed");
        assert!(run.ended_at.is_some());
        assert!(run.error.as_deref().unwrap().contains("派工写入故障"));
        let waiting = crate::store::instructions::get(&conn, &instruction.id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.turn_count, 1);
        assert!(waiting.wait_reason.unwrap().contains("派工写入故障"));
        assert_eq!(store_projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        let history = messages::list(&conn, &project_id, None, 200).unwrap();
        assert!(history.iter().any(|m| m.sender_type == "system" && m.content.contains("派工写入故障")));
        assert!(crate::store::instructions::list_tasks(&conn, &instruction.id).unwrap().is_empty());
        // 重复结果不再写消息，也不覆盖已经保存的失败事实。
        assert!(apply_team_outcome(&conn, &turn.run_id, &result).is_err());
        assert_eq!(messages::list(&conn, &project_id, None, 200).unwrap(), history);
        assert_eq!(runs::get(&conn, &turn.run_id).unwrap(), run);
        conn.execute_batch("DROP TRIGGER reject_batch;").unwrap();
        crate::orchestrator::resume_instruction(&conn, &instruction.id, "retry", None).unwrap();
        let retry = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        apply_team_outcome(&conn, &retry.run_id, &result).unwrap();
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().phase, "execute");
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().turn_count, 2);
        assert!(apply_team_outcome(&conn, &turn.run_id, &result).is_err());
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().status, "running");
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().phase, "execute");
    }

    #[test]
    fn applying_execute_outcome_failure_preserves_report_and_blocks_replay() {
        let (state, _folder, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        let source = messages::insert(&conn, &project_id, "user", None, "instruction", "校验").unwrap();
        let instruction = crate::store::instructions::insert_instruction(&conn, &project_id, source.id, "team", None, "triage").unwrap();
        let leader = agents::list(&conn, &project_id).unwrap().remove(0);
        let tasks = (0..2).map(|i| crate::store::instructions::NewTask {
            assignee_agent_id: leader.id.clone(), title: format!("任务 {i}"), detail: "执行".into(), replaces_task_id: None, deliverables: None,
        }).collect::<Vec<_>>();
        let batch = crate::store::instructions::insert_batch(&conn, &instruction.id, Some(&leader.id), "按顺序执行", &tasks).unwrap();
        conn.execute("UPDATE instructions SET phase='execute' WHERE id=?1", [&instruction.id]).unwrap();
        let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        conn.execute_batch("CREATE TEMP TRIGGER reject_report BEFORE UPDATE ON tasks WHEN NEW.status='done' BEGIN SELECT RAISE(ABORT, '任务收尾故障'); END;").unwrap();
        assert!(apply_team_outcome(&conn, &turn.run_id, &outcome("ok")).is_err());
        assert_eq!(runs::get(&conn, &turn.run_id).unwrap().status, "failed");
        assert_eq!(crate::store::instructions::get_task(&conn, &batch.tasks[0].id).unwrap().status, "failed");
        assert_eq!(crate::store::instructions::get_task(&conn, &batch.tasks[1].id).unwrap().status, "cancelled");
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().status, "waiting_user");
        assert!(messages::list(&conn, &project_id, None, 200).unwrap().iter().any(|m| m.kind == "report" && m.content == "最终正文"));
        assert!(crate::orchestrator::resume_instruction(&conn, &instruction.id, "retry", None).is_err());
    }

    #[test]
    fn team_cleanup_uncertainty_pauses_scheduling_and_prevents_elevated_replay() {
        use crate::orchestrator;
        use crate::store::instructions;

        let (state, _folder, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        store_projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        let instruction = orchestrator::begin_user_instruction(&conn, &project_id, "写入交付文件").unwrap();
        let leader = agents::list(&conn, &project_id).unwrap().remove(0);
        let tasks: Vec<_> = ["写文件", "检查文件"].into_iter().map(|title| instructions::NewTask {
            assignee_agent_id: leader.id.clone(), title: title.into(), detail: "执行".into(), replaces_task_id: None, deliverables: None
        }).collect();
        let batch = instructions::insert_batch(&conn, &instruction.id, Some(&leader.id), "顺序执行", &tasks).unwrap();
        conn.execute("UPDATE instructions SET phase='execute' WHERE id=?1", [&instruction.id]).unwrap();
        let turn = orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        orchestrator::queue_user_text(&conn, &project_id, "补充要求").unwrap();

        let mut result = outcome("failed");
        result.cleanup_complete = false;
        result.error = Some("进程树清理未完成，请人工确认后再运行".into());
        result.denial = Some(crate::adapters::Denial {
            tool: "terminal".into(), detail: "权限不足".into(), source: crate::adapters::DenialSource::Adapter,
        });
        apply_team_outcome(&conn, &turn.run_id, &result).unwrap();

        let run = runs::get(&conn, &turn.run_id).unwrap();
        assert_eq!(run.status, "interrupted");
        assert_eq!(run.error, result.error);
        assert_eq!(instructions::get_task(&conn, &batch.tasks[0].id).unwrap().status, "failed");
        assert_eq!(instructions::get_task(&conn, &batch.tasks[1].id).unwrap().status, "cancelled");
        assert_eq!(instructions::list_inputs(&conn, &instruction.id).unwrap()[0].status, "cancelled");
        assert_eq!(instructions::get(&conn, &instruction.id).unwrap().status, "waiting_user");
        assert_eq!(store_projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        assert!(orchestrator::advance(&conn, &project_id).unwrap().is_empty());
        assert!(messages::list(&conn, &project_id, None, 20).unwrap().iter().any(|message| {
            message.kind == "report" && message.content == "部分正文"
        }));
    }

    #[test]
    fn team_cleanup_blocks_mark_started_and_allows_confirming_a_stopped_run() {
        let (state, folder, project_id, other_project_id, cli) = setup();
        let folder = folder.path().canonicalize().unwrap();
        let hold = "团队预留";
        {
            let mut runtime = state.runtime_lock().unwrap();
            runtime.reserve(&project_id, hold).unwrap();
            runtime.reserve_directory(&folder, hold).unwrap();
        }
        let turn = {
            let conn = state.db_lock().unwrap();
            crate::orchestrator::begin_user_instruction(&conn, &project_id, "校验").unwrap();
            let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
            save_owner(&conn, &state.new_owner(&turn.run_id, Some(&project_id), None, &folder)).unwrap();
            turn
        };
        state.mark_started_under(&project_id, hold, &turn.run_id, 123456).unwrap();
        {
            let conn = state.db_lock().unwrap();
            crate::orchestrator::stop_instruction(&conn, &project_id).unwrap();
            let mut owner = load_owners(&conn).unwrap().into_iter().find(|owner| owner.run_id == turn.run_id).unwrap();
            owner.cleanup_required = true;
            save_owner(&conn, &owner).unwrap();
        }
        state.runtime_lock().unwrap().block_directory(folder, &turn.run_id);
        assert!(state.mark_started_under(&project_id, hold, &turn.run_id, 234567).is_err());
        assert!(state.confirm_cleanup(&turn.run_id).is_err());
        state.runtime_lock().unwrap().remove(&project_id, hold);

        assert!(state.prepare_send(&other_project_id, "新回合", &cli).is_err());
        state.confirm_cleanup(&turn.run_id).unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(runs::get(&conn, &turn.run_id).unwrap().status, "cancelled");
        drop(conn);
        assert!(state.prepare_send(&other_project_id, "新回合", &cli).is_ok());
    }

    #[test]
    fn team_cleanup_rejects_recovery_without_changing_instructions_tasks_or_messages() {
        use crate::orchestrator;
        use crate::store::instructions;

        let (state, folder, project_id, other_project_id, _) = setup();
        let (instruction, task, messages_before, prior_run) = {
            let conn = state.db_lock().unwrap();
            let instruction = orchestrator::begin_user_instruction(&conn, &project_id, "执行任务").unwrap();
            let leader = agents::list(&conn, &project_id).unwrap().remove(0);
            let batch = instructions::insert_batch(&conn, &instruction.id, Some(&leader.id), "执行", &[instructions::NewTask {
                assignee_agent_id: leader.id.clone(), title: "任务".into(), detail: "写入".into(), replaces_task_id: None, deliverables: None
            }]).unwrap();
            let task_id = &batch.tasks[0].id;
            let turn = orchestrator::advance(&conn, &project_id).unwrap().remove(0);
            orchestrator::stop_instruction(&conn, &project_id).unwrap();
            conn.execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", [task_id]).unwrap();
            let mut owner = state.new_owner(&turn.run_id, Some(&other_project_id), None, &folder.path().canonicalize().unwrap());
            owner.cleanup_required = true;
            save_owner(&conn, &owner).unwrap();
            (instructions::get(&conn, &instruction.id).unwrap(), instructions::get_task(&conn, task_id).unwrap(),
                messages::list(&conn, &project_id, None, 20).unwrap(), turn.run_id)
        };
        for result in [state.resume_team(&instruction.id, "retry", None),
            state.resume_team(&instruction.id, "supplement", Some("补充内容")), state.authorize_blocked_team_task(&task.id)] {
            assert!(result.unwrap_err().to_string().contains("清理"));
        }
        for text in ["发送新指令", "@组长 新任务"] {
            assert!(state.accept_team_message(&project_id, text).err().unwrap().to_string().contains("清理"));
        }
        {
            let conn = state.db_lock().unwrap();
            assert_eq!(instructions::get(&conn, &instruction.id).unwrap(), instruction);
            assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "blocked");
            assert_eq!(messages::list(&conn, &project_id, None, 20).unwrap(), messages_before);
            assert_eq!(store_projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        }
        let abandoned = state.resume_team(&instruction.id, "abandon", None).unwrap();
        assert_eq!(abandoned.status, "abandoned");
        state.confirm_cleanup(&prior_run).unwrap();
    }

    #[test]
    fn unstarted_team_terminal_reports_saved_cancellation() {
        let (state, _, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        crate::orchestrator::begin_user_instruction(&conn, &project_id, "执行任务").unwrap();
        let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        crate::orchestrator::stop_instruction(&conn, &project_id).unwrap();
        let saved = runs::get(&conn, &turn.run_id).unwrap();
        let (status, error) = unstarted_team_terminal(&conn, &turn.run_id, "运行预留已失效".into());
        assert_eq!(status, "cancelled");
        assert_eq!(error, saved.error);
    }

    #[test]
    fn applying_stopped_team_outcome_does_not_revive_instruction() {
        let (state, _folder, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        let source = messages::insert(&conn, &project_id, "user", None, "instruction", "校验").unwrap();
        let instruction = crate::store::instructions::insert_instruction(&conn, &project_id, source.id, "team", None, "triage").unwrap();
        let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        crate::orchestrator::stop_instruction(&conn, &project_id).unwrap();
        let before = messages::list(&conn, &project_id, None, 200).unwrap();
        let waiting = crate::store::instructions::get(&conn, &instruction.id).unwrap();
        assert!(apply_team_outcome(&conn, &turn.run_id, &outcome("ok")).is_err());
        assert_eq!(runs::get(&conn, &turn.run_id).unwrap().status, "cancelled");
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap(), waiting);
        assert_eq!(messages::list(&conn, &project_id, None, 200).unwrap(), before);
    }
    #[test]
    fn applying_execution_result_after_guard_pause_closes_task_without_changing_wait_reason() {
        let (state, _folder, project_id, _, _) = setup();
        let conn = state.db_lock().unwrap();
        let source = messages::insert(&conn, &project_id, "user", None, "instruction", "校验").unwrap();
        let instruction = crate::store::instructions::insert_instruction(&conn, &project_id, source.id, "team", None, "triage").unwrap();
        let leader = agents::list(&conn, &project_id).unwrap().remove(0);
        let batch = crate::store::instructions::insert_batch(&conn, &instruction.id, Some(&leader.id), "校验", &[
            crate::store::instructions::NewTask { assignee_agent_id: leader.id.clone(), title: "任务".into(), detail: "执行".into(), replaces_task_id: None , deliverables: None},
        ]).unwrap();
        conn.execute("UPDATE instructions SET phase='execute' WHERE id=?1", [&instruction.id]).unwrap();
        let turn = crate::orchestrator::advance(&conn, &project_id).unwrap().remove(0);
        // 会话重建预留失败时，护栏会先暂停指令，再收取原回合结果。
        conn.execute("UPDATE instructions SET status='waiting_user',wait_reason='回合上限' WHERE id=?1", [&instruction.id]).unwrap();
        conn.execute("UPDATE projects SET status='waiting_user' WHERE id=?1", [&project_id]).unwrap();
        assert!(apply_team_outcome(&conn, &turn.run_id, &outcome("failed")).is_err());
        assert_eq!(runs::get(&conn, &turn.run_id).unwrap().status, "failed");
        assert_eq!(crate::store::instructions::get_task(&conn, &batch.tasks[0].id).unwrap().status, "failed");
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().wait_reason.as_deref(), Some("回合上限"));
        assert_eq!(store_projects::get(&conn, &project_id).unwrap().status, "waiting_user");
    }
    #[test]
    fn idle_mention_records_a_direct_instruction_and_completion_closes_it() {
        let (state, _folder, first, _second, cli) = setup();
        let started = state.prepare_send(&first, "@组长 改一句文案", &cli).unwrap();
        let conn = state.db_lock().unwrap();
        let instruction = crate::store::instructions::active_instruction(&conn, &first).unwrap().unwrap();
        assert_eq!(instruction.kind, "direct");
        assert_eq!(instruction.phase, "direct");
        assert_eq!(runs::get(&conn, &started.run_id).unwrap().status, "running");
        drop(conn);
        state.finish_project(&started, outcome("ok")).unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(crate::store::instructions::get(&conn, &instruction.id).unwrap().status, "completed");
        assert_eq!(store_projects::get(&conn, &first).unwrap().status, "idle");
        assert!(crate::store::instructions::active_instruction(&conn, &first).unwrap().is_none());
    }
    fn run_models(state: &AppState, run_id: &str) -> (Option<String>, Option<String>) {
        state.db_lock().unwrap().query_row("SELECT requested_model, reported_model FROM runs WHERE id=?1", [run_id],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
    }
    #[test]
    fn direct_run_records_requested_model_at_start_and_reported_model_from_events() {
        let (state, _folder, first, _second, cli) = setup();
        // 没有指定模型、也没有 CLI 默认模型：请求值为空。
        let plain = state.prepare_send(&first, "无模型", &cli).unwrap();
        assert_eq!(run_models(&state, &plain.run_id), (None, None));
        state.finish_project(&plain, outcome("ok")).unwrap();

        let agent_id = agents::list(&state.db_lock().unwrap(), &first).unwrap().remove(0).id;
        state.db_lock().unwrap().execute("UPDATE agents SET model='成员模型' WHERE id=?1", [&agent_id]).unwrap();
        let started = state.prepare_send(&first, "有模型", &cli).unwrap();
        assert_eq!(run_models(&state, &started.run_id), (Some("成员模型".into()), None));
        state.apply_project_event(&started, AgentEvent::ModelReported { model: "实际模型".into() }).unwrap();
        assert_eq!(run_models(&state, &started.run_id), (Some("成员模型".into()), Some("实际模型".into())));
        state.finish_project(&started, outcome("ok")).unwrap();
        // 运行结束后迟到的事件不再改写。
        assert!(state.apply_project_event(&started, AgentEvent::ModelReported { model: "迟到".into() }).unwrap().is_empty());
        assert_eq!(run_models(&state, &started.run_id), (Some("成员模型".into()), Some("实际模型".into())));
    }
    #[test]
    fn team_turn_records_reported_model_on_its_run_and_ignores_other_events() {
        let (state, _folder, first, _second, cli) = setup();
        let started = state.prepare_send(&first, "团队回合", &cli).unwrap();
        record_reported_model(&state, &started.run_id, &AgentEvent::TextDelta { text: "正文".into() });
        record_reported_model(&state, &started.run_id, &AgentEvent::SessionStarted { session_id: "s".into() });
        assert_eq!(run_models(&state, &started.run_id), (None, None));
        record_reported_model(&state, &started.run_id, &AgentEvent::ModelReported { model: "claude-sonnet-5-5".into() });
        assert_eq!(run_models(&state, &started.run_id), (None, Some("claude-sonnet-5-5".into())));
        record_requested_model(&state, &started.run_id, Some("sonnet"));
        assert_eq!(run_models(&state, &started.run_id), (Some("sonnet".into()), Some("claude-sonnet-5-5".into())));
        record_requested_model(&state, &started.run_id, None);
        assert_eq!(run_models(&state, &started.run_id), (None, Some("claude-sonnet-5-5".into())));
    }
    #[test]
    fn launched_existing_message_records_requested_model() {
        let (state, _folder, first, _second, cli) = setup();
        let user = {
            let conn = state.db_lock().unwrap();
            let agent_id = agents::list(&conn, &first).unwrap().remove(0).id;
            conn.execute("UPDATE agents SET model='成员模型' WHERE id=?1", [&agent_id]).unwrap();
            messages::insert(&conn, &first, "user", None, "chat", "@组长 已落库的消息").unwrap()
        };
        let started = state.launch_existing_message(&first, user.id, &cli).unwrap();
        assert_eq!(run_models(&state, &started.run_id), (Some("成员模型".into()), None));
    }
    #[test]
    fn direct_placeholder_messages_link_to_their_run_and_user_messages_do_not() {
        let (state, _folder, first, _second, cli) = setup();
        let started = state.prepare_send(&first, "有模型", &cli).unwrap();
        record_requested_model(&state, &started.run_id, Some("请求值"));
        {
            let conn = state.db_lock().unwrap();
            conn.execute("UPDATE runs SET reported_model='报告值' WHERE id=?1", [&started.run_id]).unwrap();
            let placeholder = messages::get(&conn, started.agent_message_id).unwrap();
            assert_eq!(placeholder.model_info, Some(messages::ModelInfo { requested_model: Some("请求值".into()), reported_model: Some("报告值".into()), run_status: Some("running".into()) }));
            assert_eq!(messages::get(&conn, started.user_message.id).unwrap().model_info, None);
        }
        // 先落库再启动的路径：占位消息同样链接到运行。
        let (state, _folder, first, _second, cli) = setup();
        let user = messages::insert(&state.db_lock().unwrap(), &first, "user", None, "chat", "@组长 已落库的消息").unwrap();
        let started = state.launch_existing_message(&first, user.id, &cli).unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(messages::get(&conn, started.agent_message_id).unwrap().model_info,
            Some(messages::ModelInfo { requested_model: None, reported_model: None, run_status: Some("running".into()) }));
        assert_eq!(messages::get(&conn, user.id).unwrap().model_info, None);
    }
    #[test]
    fn rebuilt_session_relinks_the_placeholder_message_to_the_new_run() {
        let (state, _folder, first, _second, cli) = setup();
        let mut started = state.prepare_send(&first, "重建会话", &cli).unwrap();
        let old_run_id = started.run_id.clone();
        {
            let conn = state.db_lock().unwrap();
            conn.execute("UPDATE runs SET requested_model='旧请求', reported_model='旧报告' WHERE id=?1", [&old_run_id]).unwrap();
            conn.execute("UPDATE agents SET model='新请求' WHERE id=?1", [&started.prepared.agent.id]).unwrap();
            let before = messages::get(&conn, started.agent_message_id).unwrap();
            assert_eq!(before.model_info, Some(messages::ModelInfo { requested_model: Some("旧请求".into()), reported_model: Some("旧报告".into()), run_status: Some("running".into()) }));
        }
        state.rebuild_started(&mut started, &cli, &outcome("failed")).unwrap();
        assert_ne!(started.run_id, old_run_id);
        let conn = state.db_lock().unwrap();
        // 占位消息改链到新运行：显示新运行的请求值，而不是失败的旧运行的值。
        assert_eq!(messages::get(&conn, started.agent_message_id).unwrap().model_info,
            Some(messages::ModelInfo { requested_model: Some("新请求".into()), reported_model: None, run_status: Some("running".into()) }));
    }
    #[test]
    #[cfg(unix)]
    fn symlink_directory_alias_cannot_execute_concurrently() {
        let (state, folder, first, second, cli) = setup();
        let alias_root = tempfile::tempdir().unwrap(); let alias = alias_root.path().join("别名");
        std::os::unix::fs::symlink(folder.path(), &alias).unwrap();
        store_projects::update(&state.db_lock().unwrap(), &second, "乙", "", alias.to_str().unwrap()).unwrap();
        state.prepare_send(&first, "开始", &cli).unwrap();
        assert!(state.prepare_send(&second, "别名启动", &cli).is_err());
    }
    #[test]
    fn same_cli_session_is_exclusive_even_across_different_directories() {
        let (state, _folder, first, second, cli) = setup(); let other = tempfile::tempdir().unwrap();
        {
            let conn = state.db_lock().unwrap(); store_projects::update(&conn, &second, "乙", "", other.path().to_str().unwrap()).unwrap();
            for pid in [&first, &second] { let agent = agents::list(&conn, pid).unwrap().remove(0); agents::set_session(&conn, &agent.id, Some("same-thread")).unwrap(); }
        }
        state.prepare_send(&first, "开始", &cli).unwrap();
        assert!(state.prepare_send(&second, "重复续接", &cli).is_err());
    }
    #[test]
    fn cancellation_generation_rejects_late_deltas_and_completion_cannot_revive() {
        let (state, _folder, first, _second, cli) = setup(); let started = state.prepare_send(&first, "开始", &cli).unwrap();
        let events = state.apply_project_event(&started, AgentEvent::TextDelta { text: "部分".into() }).unwrap();
        assert_eq!(events[0].1["seq"], 1); assert_eq!(events[0].1["projectId"], first);
        state.runtime_lock().unwrap().cancel(&first); state.runtime_lock().unwrap().cancel(&first);
        assert_eq!(state.runtime_lock().unwrap().generations[&started.run_id], 1);
        assert!(state.apply_project_event(&started, AgentEvent::TextDelta { text: "迟到".into() }).unwrap().is_empty());
        let mut out = outcome("ok"); out.partial_text = "部分".into();
        let finished = state.finish_project(&started, out).unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(runs::get(&conn, &started.run_id).unwrap().status, "cancelled");
        assert_eq!(messages::get(&conn, started.agent_message_id).unwrap().content, "部分");
        assert!(load_owners(&conn).unwrap().is_empty()); drop(conn);
        assert_eq!(finished.last().unwrap().1["status"], "cancelled");
        assert!(state.finish_project(&started, outcome("ok")).unwrap().is_empty());
        assert!(state.runtime_snapshot(&first).unwrap().active.is_none());
    }
    #[test]
    fn final_message_replaces_partial_and_old_run_cannot_remove_new() {
        let (state, _folder, first, _second, cli) = setup(); let started = state.prepare_send(&first, "开始", &cli).unwrap();
        state.apply_project_event(&started, AgentEvent::SessionStarted { session_id: "session-1".into() }).unwrap();
        state.apply_project_event(&started, AgentEvent::TextDelta { text: "临时过程".into() }).unwrap();
        state.finish_project(&started, outcome("ok")).unwrap();
        {
            let conn = state.db_lock().unwrap();
            assert_eq!(messages::get(&conn, started.agent_message_id).unwrap().content, "最终正文");
            let agent = agents::get(&conn, &started.prepared.agent.id).unwrap();
            assert_eq!(agent.session_id.as_deref(), Some("session-1"));
            assert_eq!(agent.last_seen_message_id, Some(started.user_message.id));
        }
        let new = state.prepare_send(&first, "下一回合", &cli).unwrap();
        assert!(state.finish_project(&started, outcome("failed")).unwrap().is_empty());
        assert_eq!(state.runtime_snapshot(&first).unwrap().active.unwrap().run_id, new.run_id);
    }
    #[test]
    fn recover_fails_in_progress_tasks_and_does_not_rewrite_sent_prompts() {
        let (state, _folder, first, second, cli) = setup();
        let started = state.prepare_send(&first, "开始执行", &cli).unwrap();
        state.mark_started(&first, &started.run_id, 424242).unwrap();
        let (instruction_id, running_task, pending_task, done_task, queued_id, done_input, prompt) = {
            let conn = state.db_lock().unwrap();
            let prompt = runs::get(&conn, &started.run_id).unwrap().command;
            let agent = agents::list(&conn, &first).unwrap().remove(0);
            let source = messages::insert(&conn, &first, "user", None, "instruction", "做首页").unwrap();
            let instruction = crate::store::instructions::insert_instruction(&conn, &first, source.id, "team", None, "execute").unwrap();
            let batch = crate::store::instructions::insert_batch(
                &conn,
                &instruction.id,
                Some(&agent.id),
                "先做三步",
                &[
                    crate::store::instructions::NewTask { assignee_agent_id: agent.id.clone(), title: "正在写".into(), detail: "执行中".into(), replaces_task_id: None , deliverables: None},
                    crate::store::instructions::NewTask { assignee_agent_id: agent.id.clone(), title: "还没开始".into(), detail: "未启动".into(), replaces_task_id: None , deliverables: None},
                    crate::store::instructions::NewTask { assignee_agent_id: agent.id.clone(), title: "已经做完".into(), detail: "保持完成".into(), replaces_task_id: None , deliverables: None},
                ],
            ).unwrap();
            conn.execute("UPDATE tasks SET status = 'running' WHERE id = ?1", [&batch.tasks[0].id]).unwrap();
            conn.execute("UPDATE tasks SET status = 'done', finished_at = 1 WHERE id = ?1", [&batch.tasks[2].id]).unwrap();
            conn.execute("UPDATE instructions SET turn_count = 4 WHERE id = ?1", [&instruction.id]).unwrap();
            let queued_message = messages::insert(&conn, &first, "user", None, "chat", "排队的补充").unwrap();
            let queued = crate::store::instructions::enqueue_input(&conn, &instruction.id, queued_message.id, "supplement", None).unwrap();
            let done_message = messages::insert(&conn, &first, "user", None, "chat", "已经入队并处理").unwrap();
            let done_input = crate::store::instructions::enqueue_input(&conn, &instruction.id, done_message.id, "supplement", None).unwrap();
            conn.execute("UPDATE instruction_inputs SET status = 'done' WHERE id = ?1", [&done_input.id]).unwrap();
            (instruction.id, batch.tasks[0].id.clone(), batch.tasks[1].id.clone(), batch.tasks[2].id.clone(), queued.id, done_input.id, prompt)
        };
        state.recover().unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(crate::store::instructions::get_task(&conn, &running_task).unwrap().status, "failed");
        assert_eq!(crate::store::instructions::get_task(&conn, &pending_task).unwrap().status, "cancelled");
        assert_eq!(crate::store::instructions::get_task(&conn, &done_task).unwrap().status, "done");
        assert_eq!(crate::store::instructions::list_inputs(&conn, &instruction_id).unwrap().iter().find(|input| input.id == queued_id).unwrap().status, "cancelled");
        assert_eq!(crate::store::instructions::list_inputs(&conn, &instruction_id).unwrap().iter().find(|input| input.id == done_input).unwrap().status, "done");
        let instruction = crate::store::instructions::get(&conn, &instruction_id).unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert_eq!(instruction.phase, "execute");
        assert_eq!(instruction.turn_count, 4);
        assert!(instruction.wait_reason.unwrap_or_default().contains("未自动重跑"));
        let run = runs::get(&conn, &started.run_id).unwrap();
        assert_eq!(run.status, "interrupted");
        assert_eq!(run.command, prompt);
        assert_eq!(store_projects::get(&conn, &first).unwrap().status, "waiting_user");
        let owner = load_owners(&conn).unwrap().into_iter().find(|owner| owner.run_id == started.run_id).unwrap();
        assert_eq!(owner.pid, Some(424242));
        assert!(owner.cleanup_required);
        drop(conn);
        state.runtime_lock().unwrap().runs.clear();
        state.runtime_lock().unwrap().snapshots.clear();
        assert!(state.prepare_send(&second, "必须阻塞", &cli).is_err());
    }

    #[test]
    fn rule_changes_append_a_folded_notice_without_rewriting_sent_prompts() {
        let (state, _folder, first, _second, _cli) = setup();
        let (run_id, sent_id) = {
            let conn = state.db_lock().unwrap();
            let agent = agents::list(&conn, &first).unwrap().remove(0);
            let run = runs::insert_running(&conn, Some(&agent.id), "execute", "已发出的提示词标记", None).unwrap();
            let sent = messages::insert(&conn, &first, "agent", Some(&agent.id), "chat", "已发出的提示词标记").unwrap();
            (run.id, sent.id)
        };
        let added = "# 协作\n这是新增全文";
        state.save_rule_for_project(&first, "协作规范.md", added).unwrap();
        state.save_rule_for_project(&first, "协作规范.md", "# 协作\n这是替换全文").unwrap();
        state.save_rule_for_project(&first, "开发规范.md", "开发正文").unwrap();
        state.delete_rule_for_project(&first, "开发规范.md").unwrap();
        state.delete_rule_for_project(&first, "协作规范.md").unwrap();
        assert!(state.save_rule_for_project(&first, "../逃逸.md", "x").is_err());
        let conn = state.db_lock().unwrap();
        assert_eq!(runs::get(&conn, &run_id).unwrap().command, "已发出的提示词标记");
        assert_eq!(runs::get(&conn, &run_id).unwrap().status, "running");
        assert_eq!(messages::get(&conn, sent_id).unwrap().content, "已发出的提示词标记");
        let notices: Vec<_> = messages::list(&conn, &first, None, 20).unwrap().into_iter().filter(|message| message.kind == "system" && message.sender_type == "system").collect();
        assert_eq!(notices.len(), 5);
        assert!(notices[0].content.contains("操作：新增") && notices[0].content.contains(added) && notices[0].content.contains("失效"));
        assert!(notices[1].content.contains("操作：替换") && notices[1].content.contains("这是替换全文"));
        assert!(notices[2].content.contains("操作：新增") && notices[2].content.contains("开发规范.md") && notices[2].content.contains("协作规范.md"));
        assert!(notices[3].content.contains("操作：删除") && notices[3].content.contains("协作规范.md") && !notices[3].content.contains("开发正文"));
        assert!(notices[4].content.contains("旧规章全部失效，当前暂无规章"), "{}", notices[4].content);
        assert!(notices[4].content.contains("规章版本：none"), "{}", notices[4].content);
        let replaced_version = format!("规章版本：协作规范.md:{}", "# 协作\n这是替换全文".len());
        assert!(notices[1].content.contains(&replaced_version), "{}", notices[1].content);
    }

    #[test]
    fn restart_and_uncertain_cleanup_block_directory_until_explicit_confirmation() {
        let (state, _folder, first, second, cli) = setup(); let started = state.prepare_send(&first, "开始", &cli).unwrap();
        state.recover().unwrap();
        state.runtime_lock().unwrap().runs.clear(); state.runtime_lock().unwrap().snapshots.clear();
        assert_eq!(runs::get(&state.db_lock().unwrap(), &started.run_id).unwrap().status, "interrupted");
        assert_eq!(store_projects::get(&state.db_lock().unwrap(), &first).unwrap().status, "waiting_user");
        assert_eq!(state.runtime_snapshot(&second).unwrap().cleanup_required.len(), 1);
        assert!(state.prepare_send(&second, "必须阻塞", &cli).is_err());
        state.confirm_cleanup(&started.run_id).unwrap();
        assert!(state.runtime_snapshot(&second).unwrap().cleanup_required.is_empty());
        let next = state.prepare_send(&second, "已人工处理", &cli).unwrap();
        assert!(state.confirm_cleanup(&next.run_id).is_err());
        let mut out = outcome("failed"); out.cleanup_complete = false;
        state.finish_project(&next, out).unwrap();
        assert_eq!(runs::get(&state.db_lock().unwrap(), &next.run_id).unwrap().status, "interrupted");
        assert_eq!(state.runtime_snapshot(&first).unwrap().cleanup_required.len(), 1);
    }
    #[test]
    fn shutdown_cancels_every_owner_and_rejects_new_reservations() {
        let mut runtime = ActiveRuns::default(); let project = runtime.reserve("project", "run-1").unwrap();
        let draft = runtime.reserve("draft:test", "run-2").unwrap();
        runtime.cancel_all(); assert!(*project.borrow() && *draft.borrow());
        assert!(runtime.reserve("new", "run-3").is_err());
    }

    #[test]
    #[ignore = "仅供隔离子进程调用"]
    fn crash_helper() {
        let db = std::env::var("IMATES_CRASH_DB").unwrap();
        let folder = std::fs::canonicalize(std::env::var("IMATES_CRASH_DIR").unwrap()).unwrap();
        let conn = crate::store::open(std::path::Path::new(&db)).unwrap();
        let project = store_projects::create(&conn, "甲", "", folder.to_str().unwrap()).unwrap();
        let input = NewAgent { name: "组长".into(), role: "开发".into(),
            persona: "## 定位\n开发\n## 职责\n测试\n## 边界\n不越界\n## 工作风格\n务实".into(),
            cli: "codex".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None };
        let agent = agents::create(&conn, &project.id, &input).unwrap();
        let run = runs::insert_running(&conn, Some(&agent.id), "execute", "probe", None).unwrap();
        let mut sleeper = {
            #[cfg(windows)]
            { let mut command = std::process::Command::new("cmd.exe"); command.args(["/D", "/C", "ping -n 30 127.0.0.1 >NUL"]); command }
            #[cfg(unix)]
            { let mut command = std::process::Command::new("sleep"); command.arg("30"); command }
        };
        sleeper.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; sleeper.creation_flags(0x0800_0000); }
        let sleeper = sleeper.spawn().unwrap();
        let owner = RuntimeOwner { run_id: run.id.clone(), project_id: Some(project.id.clone()), draft_id: None,
            folder_path: folder.to_string_lossy().into_owned(), pid: Some(sleeper.id()), process_group: Some(sleeper.id()),
            nonce: "nonce".into(), instance: "crash-test".into(), started_at: 1, cleanup_required: false };
        save_owner(&conn, &owner).unwrap();
        drop(conn);
        std::fs::write(folder.join("ready"), format!("{}\n{}\n{}", run.id, project.id, sleeper.id())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(40));
    }

    #[test]
    fn killed_process_reopen_blocks_directory_until_confirm() {
        let root = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let db = root.path().join("imates.db");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--ignored", "--exact", "commands::integration_tests::crash_helper", "--nocapture"]);
        child.env("IMATES_CRASH_DB", &db).env("IMATES_CRASH_DIR", folder.path());
        child.stdin(std::process::Stdio::null());
        let mut child = child.spawn().unwrap();
        let ready = folder.path().join("ready");
        let started = std::time::Instant::now();
        while !ready.exists() && started.elapsed() < std::time::Duration::from_secs(15) {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert!(ready.exists(), "崩溃辅助进程没有写好数据库");
        let text = std::fs::read_to_string(&ready).unwrap();
        let mut lines = text.lines();
        let run_id = lines.next().unwrap().to_string();
        let project_id = lines.next().unwrap().to_string();
        let sleeper_pid: u32 = lines.next().unwrap().trim().parse().unwrap();
        kill_pid(child.id(), false);
        let _ = child.wait();
        let cli = crate::cli_registry::ResolvedCli { info: CliInfo { id: "codex".into(), label: "Codex".into(), installed: true,
            supported: true, path: Some("/bin/test".into()), version: None }, program: "/bin/test".into(), path_env: "/bin".into(),
            environment_source: crate::cli_registry::EnvironmentSource::Process };
        let state = AppState::new(crate::store::open(&db).unwrap(), root.path().into()).unwrap();
        assert_eq!(runs::get(&state.db_lock().unwrap(), &run_id).unwrap().status, "interrupted");
        assert_eq!(store_projects::get(&state.db_lock().unwrap(), &project_id).unwrap().status, "waiting_user");
        assert!(state.runtime_snapshot(&project_id).unwrap().active.is_none());
        assert_eq!(state.runtime_snapshot(&project_id).unwrap().cleanup_required.len(), 1);
        assert!(state.prepare_send(&project_id, "必须阻塞", &cli).is_err());
        let sleeper_alive = process_alive(sleeper_pid);
        state.confirm_cleanup(&run_id).unwrap();
        assert!(state.runtime_snapshot(&project_id).unwrap().cleanup_required.is_empty());
        assert!(state.prepare_send(&project_id, "已人工处理", &cli).is_ok());
        assert!(sleeper_alive, "数据库标成 interrupted 时，残留子进程应仍在；测试环境若用作业对象连带结束它，这条会失败");
        assert!(process_alive(sleeper_pid), "确认清理不应把残留进程杀掉");
        kill_pid(sleeper_pid, true);
    }

    fn process_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output();
            let Ok(output) = output else { return false };
            let text = String::from_utf8_lossy(&output.stdout);
            return text.split(',').any(|field| field.trim().trim_matches('"') == pid.to_string());
        }
        #[cfg(unix)]
        {
            std::process::Command::new("/bin/ps").args(["-p", &pid.to_string()]).output().is_ok_and(|output| output.status.success())
        }
    }
    fn kill_pid(pid: u32, tree: bool) {
        #[cfg(windows)]
        {
            let mut args = vec!["/PID".to_string(), pid.to_string(), "/F".into()];
            if tree { args.push("/T".into()); }
            let _ = std::process::Command::new("taskkill").args(&args).stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        }
        #[cfg(unix)]
        {
            let _ = tree;
            unsafe { libc::kill(pid as i32, libc::SIGKILL); }
        }
    }
    #[test]
    fn proxy_runtime_settings_apply_to_all_clis_and_only_future_adapters() {
        let folder = tempfile::tempdir().unwrap();
        let state = AppState::new(crate::store::open_in_memory().unwrap(), folder.path().into()).unwrap();
        crate::proxy::save(&state.db_lock().unwrap(), &crate::proxy::ProxySettings {
            mode: crate::proxy::ProxyMode::Manual, url: "http://127.0.0.1:7890".into(),
        }).unwrap();
        for id in ["claude", "codex", "grok", "dsh"] {
            let cli = crate::cli_registry::ResolvedCli {
                info: crate::cli_registry::CliInfo { id: id.into(), label: id.into(), installed: true,
                    supported: true, path: Some("/bin/test".into()), version: None },
                program: "/bin/test".into(), path_env: "/bin".into(),
                environment_source: crate::cli_registry::EnvironmentSource::Process,
            };
            for mode in [RunMode::Discuss, RunMode::Execute] {
                let adapter = state.make_runtime_adapter(&cli, mode, None).unwrap();
                let environment = adapter.environment();
                for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
                    assert!(environment.contains(&(key.into(), Some("http://127.0.0.1:7890".into()))), "{id}: {key}");
                }
                crate::proxy::save(&state.db_lock().unwrap(), &crate::proxy::ProxySettings {
                    mode: crate::proxy::ProxyMode::Direct, url: String::new(),
                }).unwrap();
                assert_eq!(adapter.environment(), environment);
                let direct = state.make_runtime_adapter(&cli, mode, None).unwrap().environment();
                for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
                    assert!(direct.contains(&(key.into(), None)), "{id}: {key}");
                }
                crate::proxy::save(&state.db_lock().unwrap(), &crate::proxy::ProxySettings {
                    mode: crate::proxy::ProxyMode::Manual, url: "http://127.0.0.1:7890".into(),
                }).unwrap();
            }
        }
    }
    #[test]
    fn dsh_runtime_settings_are_shared_but_existing_adapters_keep_their_snapshot() {
        use crate::dsh_config::{self, Authentication, DshSettings, Profile};
        let folder = tempfile::tempdir().unwrap();
        let state = AppState::new(crate::store::open_in_memory().unwrap(), folder.path().into()).unwrap();
        // 隔离宿主机系统自动代理（如 CI 环境的 WPAD），聚焦验证 Dsh 运行配置快照行为。
        crate::proxy::save(&state.db_lock().unwrap(), &crate::proxy::ProxySettings {
            mode: crate::proxy::ProxyMode::Direct, url: String::new(),
        }).unwrap();
        let cli = crate::cli_registry::ResolvedCli {
            info: crate::cli_registry::CliInfo { id: "dsh".into(), label: "Dsh".into(), installed: true,
                supported: true, path: Some("/bin/test".into()), version: None },
            program: "/bin/test".into(), path_env: "/bin".into(),
            environment_source: crate::cli_registry::EnvironmentSource::Process,
        };
        for mode in [RunMode::Discuss, RunMode::Execute] {
            dsh_config::save(&state.db_lock().unwrap(), &DshSettings::default()).unwrap();
            let request = crate::adapters::TurnRequest { prompt: "测试".into(), session_id: None,
                cwd: folder.path().into(), mode, model: None };
            let legacy = state.make_runtime_adapter(&cli, mode, None).unwrap();
            dsh_config::save(&state.db_lock().unwrap(), &DshSettings { authentication: Authentication::Account, profile: Profile::Web }).unwrap();
            let account = state.make_runtime_adapter(&cli, mode, None).unwrap();
            assert!(legacy.build_command(&request).support_files.is_empty());
            let spec = account.build_command(&request);
            assert_eq!(spec.support_files.len(), 2);
            let patch: Value = serde_json::from_str(&spec.support_files[1].content).unwrap();
            assert!(patch.as_array().unwrap().iter().any(|row| row["id"] == "agent-default-model" && row["config"]["provider"] == "deepseek-account"));
            dsh_config::save(&state.db_lock().unwrap(), &DshSettings::default()).unwrap();
            assert_eq!(account.build_command(&request).support_files.len(), 2);
            assert!(state.make_runtime_adapter(&cli, mode, None).unwrap().build_command(&request).support_files.is_empty());
        }
    }

    #[test]
    fn make_adapter_covers_every_supported_cli_and_rejects_pi() {
        use crate::adapters::RunMode;
        let resolved = |id: &str| crate::cli_registry::ResolvedCli {
            info: crate::cli_registry::CliInfo { id: id.into(), label: id.into(), installed: true,
                supported: crate::cli_registry::is_supported(id), path: Some("/bin/test".into()), version: None },
            program: "/bin/test".into(), path_env: "/bin".into(),
            environment_source: crate::cli_registry::EnvironmentSource::Process,
        };
        for id in ["claude", "codex", "grok", "dsh", "pi", "antigravity"] {
            let adapter = super::make_adapter(&resolved(id), RunMode::Discuss, None).unwrap();
            assert_eq!(adapter.id(), id);
        }
        let rejected = super::make_adapter(&resolved("gemini"), RunMode::Discuss, None).err().unwrap();
        assert!(matches!(rejected, AppError::Invalid(message) if message == "CLI gemini 尚未接入，请选择已接入的 CLI"));
    }

    #[test]
    fn external_rule_edits_write_one_notice_and_app_saves_are_not_repeated() {
        let (state, folder, first, _second, _cli) = setup();
        let dir = rules::rules_dir(folder.path());
        assert!(state.sync_rules(&first).unwrap().is_none(), "首次只记录基线");
        let saved = state.save_rule_for_project(&first, "协作规范.md", "甲").unwrap();
        assert!(saved.content.contains("操作：新增"));
        assert!(state.sync_rules(&first).unwrap().is_none(), "应用内保存已经通知过，不重复");

        std::fs::write(dir.join("协作规范.md"), "乙").unwrap();
        std::fs::write(dir.join("开发规范.md"), "开发").unwrap();
        let (message, version) = state.sync_rules(&first).unwrap().unwrap();
        assert_eq!(message.sender_type, "system");
        assert_eq!(message.kind, "system");
        assert!(message.content.contains("操作：外部修改"));
        assert!(message.content.contains("替换：协作规范.md"));
        assert!(message.content.contains("新增：开发规范.md"));
        assert!(message.content.contains("协作规范.md 全文：\n乙"));
        assert_eq!(version, state.rules_version(&first).unwrap());
        assert!(state.sync_rules(&first).unwrap().is_none(), "同一变化只通知一次");

        std::fs::remove_file(dir.join("协作规范.md")).unwrap();
        std::fs::remove_file(dir.join("开发规范.md")).unwrap();
        let (cleared, version) = state.sync_rules(&first).unwrap().unwrap();
        assert!(cleared.content.contains("旧规章全部失效，当前暂无规章"));
        assert_eq!(version, "none");

        let deleted = {
            state.save_rule_for_project(&first, "写作规范.md", "写作").unwrap();
            state.delete_rule_for_project(&first, "写作规范.md").unwrap()
        };
        assert!(deleted.content.contains("操作：删除"));
        assert!(state.sync_rules(&first).unwrap().is_none());
    }

    #[test]
    fn missing_project_folder_is_not_reported_as_cleared_rules() {
        let (state, folder, first, _second, _cli) = setup();
        state.save_rule_for_project(&first, "协作规范.md", "甲").unwrap();
        let gone = folder.path().join("已移走");
        store_projects::update(&state.db_lock().unwrap(), &first, "甲", "", gone.to_str().unwrap()).unwrap();
        assert!(state.sync_rules(&first).unwrap().is_none());
    }

    #[test]
    fn recover_preserves_pending_tasks_of_already_waiting_user_instruction() {
        let (state, _folder, first, _second, _cli) = setup();
        let (blocked_task, pending_task) = {
            let conn = state.db_lock().unwrap();
            let agent = agents::list(&conn, &first).unwrap().remove(0);
            let source = messages::insert(&conn, &first, "user", None, "instruction", "需要授权的任务").unwrap();
            let instruction = crate::store::instructions::insert_instruction(&conn, &first, source.id, "team", None, "execute").unwrap();
            let batch = crate::store::instructions::insert_batch(
                &conn,
                &instruction.id,
                Some(&agent.id),
                "分两步",
                &[
                    crate::store::instructions::NewTask { assignee_agent_id: agent.id.clone(), title: "受阻步骤".into(), detail: "需要提权".into(), replaces_task_id: None , deliverables: None},
                    crate::store::instructions::NewTask { assignee_agent_id: agent.id.clone(), title: "后续步骤".into(), detail: "等第一步".into(), replaces_task_id: None , deliverables: None},
                ],
            ).unwrap();
            conn.execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", [&batch.tasks[0].id]).unwrap();
            conn.execute("UPDATE instructions SET status = 'waiting_user', wait_reason = '权限受阻' WHERE id = ?1", [&instruction.id]).unwrap();
            (batch.tasks[0].id.clone(), batch.tasks[1].id.clone())
        };
        state.recover().unwrap();
        let conn = state.db_lock().unwrap();
        assert_eq!(crate::store::instructions::get_task(&conn, &blocked_task).unwrap().status, "blocked");
        assert_eq!(crate::store::instructions::get_task(&conn, &pending_task).unwrap().status, "pending", "重启前本就 waiting_user 的后续 pending 任务不应被取消");
    }

    #[test]
    fn update_member_rejects_leader_change_while_project_running() {
        let (state, _folder, first, _second, cli) = setup();
        let member = {
            let conn = state.db_lock().unwrap();
            agents::create(&conn, &first, &NewAgent {
                name: "前端".into(), role: "前端".into(), persona: "## 定位\n\n前端\n\n## 职责\n\n写页面\n\n## 边界\n\n前端\n\n## 工作风格\n\n简洁\n".into(),
                cli: cli.info.id.clone(), model: None, is_leader: false, reasoning_effort: None, execution_permission: None,
            }).unwrap()
        };
        let _started = state.prepare_send(&first, "@前端 干活", &cli).unwrap();
        let promoted = NewAgent {
            name: member.name.clone(), role: member.role.clone(), persona: member.persona.clone(),
            cli: member.cli.clone(), model: member.model.clone(), is_leader: true,
            reasoning_effort: member.reasoning_effort.clone(), execution_permission: member.execution_permission.clone(),
        };
        assert!(state.update_member(&member.id, &promoted).is_err(), "运行中不允许更换组长");
    }

    #[test]
    fn confirm_cleanup_succeeds_even_if_runs_row_was_cascade_deleted() {
        let (state, folder, first, _second, cli) = setup();
        let started = state.prepare_send(&first, "跑一下", &cli).unwrap();
        state.mark_started(&first, &started.run_id, 99999).unwrap();
        // 模拟应用重启后的内存运行表清空
        state.runtime_lock().unwrap().remove(&first, &started.run_id);
        state.recover().unwrap();
        // 模拟历史数据中项目已被删导致 runs 行被级联清除，但 owner 阻塞记录仍在
        {
            let conn = state.db_lock().unwrap();
            conn.execute("DELETE FROM runs WHERE id = ?1", [&started.run_id]).unwrap();
        }
        state.confirm_cleanup(&started.run_id).unwrap();
        let canonical = folder.path().canonicalize().unwrap();
        assert!(!state.runtime_lock().unwrap().directories.contains_key(&canonical));
    }

    #[test]
    fn accept_team_message_rejects_new_instruction_while_team_hold_is_active() {
        let (state, _folder, first, _second, _cli) = setup();
        let _cancel = state.runtime_lock().unwrap().reserve(&first, &format!("hold:{first}")).unwrap();
        assert!(state.accept_team_message(&first, "新需求").is_err());
    }

    #[test]
    fn runtime_snapshot_includes_message_id_only_for_direct_runs() {
        let (state, _folder, first, _second, cli) = setup();
        let started = state.prepare_send(&first, "查一下", &cli).unwrap();
        let direct_snap = state.runtime_snapshot(&first).unwrap().active.unwrap();
        assert_eq!(direct_snap.message_id, Some(started.agent_message_id));
        state.runtime_lock().unwrap().remove(&first, &started.run_id);

        state.runtime_lock().unwrap().team_started(&first, RuntimeSnapshot::new(
            first.clone(), "team-run-1", started.prepared.agent.id.clone(), None, "团队讨论",
        ));
        let team_snap = state.runtime_snapshot(&first).unwrap().active.unwrap();
        assert_eq!(team_snap.message_id, None);
    }
}

