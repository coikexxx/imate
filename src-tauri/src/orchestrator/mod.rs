pub mod prompts;
pub mod protocol;
pub mod retry;
pub mod verifier;
mod intervention;
pub mod lessons;
mod outcome;
mod remedy;
mod scheduler;
mod state;

pub use intervention::{
    authorize_blocked_task, begin_user_instruction, finish_direct_instruction,
    open_direct_instruction_in, queue_user_text, resume_instruction, stop_instruction,
};
#[cfg(test)]
pub use intervention::open_direct_instruction;
#[cfg(test)]
pub use outcome::apply_outcome;
pub use outcome::{apply_outcome_with_verification, fail_launch, fail_outcome};
pub use remedy::rebuild_turn;
pub use scheduler::advance;
pub use state::TurnSpec;

#[cfg(test)]
use rusqlite::{params, Connection};
#[cfg(test)]
use remedy::{PROTOCOL_CORRECTIONS_PER_INSTRUCTION, PROTOCOL_REMEDY};
#[cfg(test)]
use state::{load_snapshot, set_phase, unread_for};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RunOutcome;
    use crate::store::agents::{self, Agent, NewAgent};
    use crate::store::instructions::{self, NewTask};
    use crate::store::{messages, open_in_memory, projects};

    const PERSONA: &str = "## 定位\n\n本人定位\n\n## 职责\n\n本人职责\n\n## 边界\n\n本人边界\n\n## 工作风格\n\n本人风格\n";

    fn setup(member_names: &[&str]) -> (rusqlite::Connection, String, Vec<Agent>) {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "网站", "登录", "/tmp/site").unwrap();
        let mut agents = Vec::new();
        let leader = agents::create(&conn, &project.id, &NewAgent {
            name: "组长".into(), role: "管理".into(), persona: PERSONA.into(),
            cli: "claude".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        agents.push(leader);
        for (index, name) in member_names.iter().enumerate() {
            agents.push(agents::create(&conn, &project.id, &NewAgent {
                name: (*name).into(), role: "开发".into(), persona: PERSONA.into(),
                cli: if index == 0 { "claude" } else { "codex" }.into(), model: None, is_leader: false,
                reasoning_effort: None, execution_permission: None,
            }).unwrap());
        }
        (conn, project.id, agents)
    }

    fn start_team(conn: &rusqlite::Connection, project_id: &str) {
        let message = messages::insert(conn, project_id, "user", None, "instruction", "给登录加上校验").unwrap();
        let instruction = instructions::insert_instruction(conn, project_id, message.id, "team", None, "triage").unwrap();
        // 与 begin_user_instruction 一致：项目开关在指令创建时快照。
        let allowed = projects::elevation_allowed(conn, project_id).unwrap();
        conn.execute("UPDATE instructions SET elevated_allowed = ?1 WHERE id = ?2", rusqlite::params![allowed, instruction.id]).unwrap();
    }

    #[test]
    fn grok_team_discuss_uses_recovery_when_last_session_was_execute() {
        let (conn, project_id, members) = setup(&["开发"]);
        let leader_id = &members[0].id;
        conn.execute("UPDATE agents SET cli='grok',session_id='旧执行会话' WHERE id=?1", [leader_id]).unwrap();
        let old = crate::store::runs::insert_running(&conn, Some(leader_id), "execute", "{}", Some("旧执行会话")).unwrap();
        crate::store::runs::finish(&conn, &old.id, "ok", Some(0), None, None).unwrap();
        start_team(&conn, &project_id);
        let turns = advance(&conn, &project_id).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].mode, "discuss");
        assert!(turns[0].prompt.contains("# 恢复包"));
        assert!(turns[0].prompt.contains("给登录加上校验"));
        let leader = agents::get(&conn, leader_id).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "discuss").unwrap(), None);
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), Some("旧执行会话"));
        let mixed = crate::store::runs::insert_running(&conn, Some(leader_id), "discuss", "{}", Some("旧执行会话")).unwrap();
        crate::store::runs::finish(&conn, &mixed.id, "ok", Some(0), None, None).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), None);
        agents::set_session(&conn, leader_id, Some("没有运行记录的会话")).unwrap();
        let leader = agents::get(&conn, leader_id).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), None);
    }

    fn ok_text(text: &str) -> RunOutcome {
        RunOutcome {
            status: "ok".into(), session_id: Some("session".into()), final_text: text.into(),
            partial_text: String::new(), usage: None, exit_code: Some(0), error: None,
            tool_seen: false, cleanup_complete: true, denial: None,
        }
    }

    fn failed_text(text: &str) -> RunOutcome {
        RunOutcome { status: "failed".into(), error: Some("执行失败".into()), ..ok_text(text) }
    }

    fn timed_out_text(text: &str) -> RunOutcome {
        RunOutcome {
            status: "timeout".into(), error: Some("回合超过总时长，已停止".into()),
            exit_code: None, ..ok_text(text)
        }
    }

    fn denied_text(text: &str, detail: &str) -> RunOutcome {
        RunOutcome {
            denial: Some(crate::adapters::Denial {
                tool: "命令".into(), detail: detail.into(), source: crate::adapters::DenialSource::Adapter,
            }),
            ..ok_text(text)
        }
    }

    fn fence(speech: &str, json: &str) -> String {
        format!("{speech}\n```imates\n{json}\n```")
    }

    fn turn_count(conn: &rusqlite::Connection, project_id: &str) -> i64 {
        instructions::active_instruction(conn, project_id).unwrap().unwrap().turn_count
    }
    #[test]
    fn cross_instruction_replacement_gets_one_correction_and_new_assignment_succeeds() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let batch = instructions::insert_batch(&conn, &old.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "旧任务".into(), detail: "旧内容".into(), replaces_task_id: None , deliverables: None},
        ]).unwrap();
        conn.execute("UPDATE tasks SET status='failed' WHERE id=?1", [&batch.tasks[0].id]).unwrap();
        conn.execute("UPDATE instructions SET status='completed' WHERE id=?1", [&old.id]).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap().remove(0);
        let bad = serde_json::json!({"action":"assign","decision":"重试","tasks":[{
            "to":"前端","title":"重试任务","detail":"检查已有产出后完成","replaces_task_id":batch.tasks[0].id
        }]}).to_string();
        apply_outcome(&conn, &first.run_id, &ok_text(&fence("重新派工。", &bad))).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &first.run_id).unwrap().status, "failed");
        let current = instructions::get(&conn, &first.instruction_id).unwrap();
        assert_eq!(current.status, "running");
        assert!(instructions::list_tasks(&conn, &current.id).unwrap().is_empty());
        let correction = advance(&conn, &project_id).unwrap().remove(0);
        assert!(correction.prompt.contains("replaces_task_id"));
        assert!(correction.prompt.contains("新建任务"));
        let good = r#"{"action":"assign","decision":"在新指令里重试","tasks":[{"to":"前端","title":"重试任务","detail":"检查已有产出后完成"}]}"#;
        apply_outcome(&conn, &correction.run_id, &ok_text(&fence("新建任务。", good))).unwrap();
        let tasks = instructions::list_tasks(&conn, &current.id).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "pending");
        let old_task = instructions::get_task(&conn, &batch.tasks[0].id).unwrap();
        assert_eq!(old_task.status, "failed");
        assert_eq!(old_task.superseded_by_task_id, None);
        assert_eq!(instructions::get(&conn, &current.id).unwrap().phase, "execute");
    }
    #[test]
    fn rework_rejects_other_instruction_old_batch_and_superseded_targets() {
        for case in ["其他指令", "旧批次", "已被替代"] {
            let (conn, project_id, roster) = setup(&["前端"]);
            let new_task = |title: &str| NewTask {
                assignee_agent_id: roster[1].id.clone(), title: title.into(),
                detail: "检查已有产出后修复".into(), replaces_task_id: None, deliverables: None
            };
            start_team(&conn, &project_id);
            let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
            let first = instructions::insert_batch(&conn, &old.id, Some(&roster[0].id), "旧决议", &[
                new_task("旧任务"),
            ]).unwrap();
            if case == "其他指令" {
                conn.execute("UPDATE instructions SET status = 'completed' WHERE id = ?1", [&old.id]).unwrap();
                start_team(&conn, &project_id);
            }
            let current = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
            let batch = instructions::insert_batch(&conn, &current.id, Some(&roster[0].id), "现行决议", &[
                new_task("本批任务"), new_task("本批另一任务"),
            ]).unwrap();
            let target = if case == "已被替代" {
                instructions::supersede_task(&conn, &batch.tasks[0].id, &batch.tasks[1].id).unwrap();
                &batch.tasks[0].id
            } else {
                &first.tasks[0].id
            };
            let report = messages::insert(&conn, &project_id, "agent", Some(&roster[1].id), "report", "原任务报告").unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'failed', finished_at = 123, report_message_id = ?2 WHERE id = ?1",
                params![target, report.id],
            ).unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&batch.tasks[1].id]).unwrap();
            set_phase(&conn, &current.id, "review").unwrap();
            let before = instructions::get_task(&conn, target).unwrap();
            let review = advance(&conn, &project_id).unwrap().remove(0);
            assert!(review.prompt.lines().any(|line| line.contains(&batch.tasks[1].id) && line.contains("当前有效批次")), "{case}");
            assert!(!review.prompt.lines().any(|line| line.contains(target) && line.contains("当前有效批次")), "{case}");
            let invalid_rework = serde_json::json!({"action":"rework","task_id":target,"feedback":"修复后复验"});
            apply_outcome(&conn, &review.run_id, &ok_text(&fence("已安排修复。", &invalid_rework.to_string()))).unwrap();
            assert_eq!(crate::store::runs::get(&conn, &review.run_id).unwrap().status, "failed", "{case}");
            assert_eq!(instructions::get(&conn, &current.id).unwrap().phase, "review", "{case}");
            assert_eq!(instructions::get_task(&conn, target).unwrap(), before, "{case}");

            let correction = advance(&conn, &project_id).unwrap().remove(0);
            assert!(correction.prompt.contains("协议纠错") && correction.prompt.contains("task_id"), "{case}");
            assert!(correction.prompt.contains("当前批次") && correction.prompt.contains("未被替代"), "{case}");
            let assign = r#"{"action":"assign","decision":"修复后复验","tasks":[{"to":"前端","title":"安排新修复","detail":"检查旧证据后做必要修正"}]}"#;
            apply_outcome(&conn, &correction.run_id, &ok_text(&fence("新建任务。", assign))).unwrap();
            let execution = advance(&conn, &project_id).unwrap().remove(0);
            let task_id = execution.task_id.as_deref().expect("重新派工必须启动实际执行回合");
            assert_ne!(task_id, target);
            assert_eq!(instructions::get_task(&conn, task_id).unwrap().title, "安排新修复");
            assert_eq!(instructions::get_task(&conn, target).unwrap(), before, "{case}");
        }
    }

    #[test]
    fn rework_revalidates_a_stashed_target_before_continuing_from_intervention() {
        let (conn, project_id, roster) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let execution = assign_one(&conn, &project_id);
        apply_outcome(&conn, &execution.run_id, &failed_text("首次执行失败")).unwrap();
        let task_id = execution.task_id.as_deref().unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "确认后继续").unwrap();
        let rework = serde_json::json!({"action":"rework","task_id":task_id,"feedback":"重做"});
        apply_outcome(&conn, &review.run_id, &ok_text(&fence("准备返工。", &rework.to_string()))).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        let waiting = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(waiting.phase, "intervention");
        assert!(load_snapshot(&waiting.context_snapshot_json).unwrap().stashed_text.is_some());
        // 模拟重新载入旧快照时，暂存动作的目标已被新批次替代。
        let inserted = instructions::insert_batch(&conn, &waiting.id, Some(&roster[0].id), "替代原任务", &[
            NewTask { assignee_agent_id: roster[1].id.clone(), title: "新任务".into(), detail: "已执行".into(),
                replaces_task_id: Some(task_id.into()) , deliverables: None},
        ]).unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&inserted.tasks[0].id]).unwrap();
        let before = instructions::get_task(&conn, task_id).unwrap();
        let reply = fence("继续。", r#"{"action":"reply","message":"继续","disposition":"continue"}"#);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&reply)).unwrap();
        assert_eq!(instructions::get_task(&conn, task_id).unwrap(), before);
        let restored = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(restored.phase, "review");
        assert!(load_snapshot(&restored.context_snapshot_json).unwrap().stashed_text.is_none());
        let reconsider = advance(&conn, &project_id).unwrap().remove(0);
        assert!(reconsider.task_id.is_none());
        assert!(reconsider.prompt.contains("暂存返工") && reconsider.prompt.contains("未被替代"));
    }

    #[test]
    fn invalid_replacement_still_invalid_after_correction_waits_for_user() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let bad = r#"{"action":"assign","decision":"替代","tasks":[{"to":"前端","title":"任务","detail":"执行","replaces_task_id":"不存在"}]}"#;
        for _ in 0..2 {
            let turn = advance(&conn, &project_id).unwrap().remove(0);
            apply_outcome(&conn, &turn.run_id, &ok_text(&fence("重新派工。", bad))).unwrap();
            assert_eq!(crate::store::runs::get(&conn, &turn.run_id).unwrap().status, "failed");
        }
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert_eq!(instruction.turn_count, 1, "纠错不占额度，两次都是同一逻辑回合");
        assert!(instruction.wait_reason.unwrap().contains("replaces_task_id"));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert!(instructions::list_tasks(&conn, &instruction.id).unwrap().is_empty());
        assert!(messages::list(&conn, &project_id, None, 200).unwrap().iter()
            .any(|message| message.sender_type == "system" && message.content.contains("replaces_task_id")));
    }

    #[test]
    fn reply_completes_the_instruction_and_lists_unresolved_tasks() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 1);
        apply_outcome(&conn, &specs[0].run_id, &ok_text(&fence("先直接答。", r#"{"action":"reply","message":"可以手写校验"}"#))).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap();
        assert!(instruction.is_none());
        let project = projects::get(&conn, &project_id).unwrap();
        assert_eq!(project.status, "idle");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|message| message.content.contains("先直接答。")));
        assert!(stored.iter().filter(|message| message.kind == "system").all(|message| !message.content.contains("未完成")));

        let message = messages::insert(&conn, &project_id, "user", None, "instruction", "再做一轮").unwrap();
        let again = instructions::insert_instruction(&conn, &project_id, message.id, "team", None, "review").unwrap();
        instructions::insert_batch(&conn, &again.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "已失败".into(), detail: "细节".into(), replaces_task_id: None , deliverables: None},
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "未执行".into(), detail: "细节".into(), replaces_task_id: None , deliverables: None},
        ]).unwrap();
        let tasks = instructions::list_tasks(&conn, &again.id).unwrap();
        conn.execute("UPDATE tasks SET status = 'failed' WHERE id = ?1", [&tasks[0].id]).unwrap();
        conn.execute("UPDATE tasks SET status = 'cancelled' WHERE id = ?1", [&tasks[1].id]).unwrap();
        conn.execute("UPDATE projects SET status = 'discussing' WHERE id = ?1", [&project_id]).unwrap();
        let review = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("交付。", r#"{"action":"reply","message":"先到这里"}"#))).unwrap();
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        let systems: Vec<_> = messages::list(&conn, &project_id, None, 20).unwrap().into_iter().filter(|message| message.kind == "system").collect();
        assert!(systems.iter().any(|message| message.content.contains("已失败") && message.content.contains("未执行")));
    }

    #[test]
    fn limits_freeze_at_first_launch_and_new_instructions_read_new_settings() {
        use crate::runtime_settings::{self, RuntimeLimits, RuntimeSettings};
        let (conn, project_id, _) = setup(&["前端"]);
        let tight = RuntimeSettings { assistant_cli: None, limits: RuntimeLimits {
            turns_per_instruction: 3, discuss_rounds: 1, execute_total_seconds: 120, ..RuntimeLimits::default() } };
        runtime_settings::save(&conn, &tight).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        assert_eq!(leader.len(), 1);
        assert_eq!(leader[0].limits, tight.limits);
        assert_eq!(leader[0].limits.runner_config().execute_timeout, std::time::Duration::from_secs(120));
        // 运行中放宽设置：进行中的指令继续用冻结的值。
        let loose = RuntimeSettings { assistant_cli: None, limits: RuntimeLimits { turns_per_instruction: 30, discuss_rounds: 3, ..RuntimeLimits::default() } };
        runtime_settings::save(&conn, &loose).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].limits, tight.limits);
        apply_outcome(&conn, &members[0].run_id, &ok_text("成员发言")).unwrap();
        let decide = advance(&conn, &project_id).unwrap();
        assert_eq!(decide.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 3);
        assert!(decide[0].prompt.contains("讨论已达 1 轮"), "{}", decide[0].prompt);
        // 冻结的 1 轮上限：再讨论是协议错误。协议纠错不占回合额度，冻结上限下照样发出。
        apply_outcome(&conn, &decide[0].run_id, &ok_text(&fence("再议。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let run = crate::store::runs::get(&conn, &decide[0].run_id).unwrap();
        assert_eq!(run.status, "failed");
        assert!(run.error.as_deref().unwrap().contains("讨论已达 1 轮"), "{:?}", run.error);
        let correction = advance(&conn, &project_id).unwrap();
        assert_eq!(correction.len(), 1, "纠错回合不受 3 回合上限阻挡");
        assert_eq!(turn_count(&conn, &project_id), 3, "纠错不增加回合数");
        assert!(correction[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &correction[0].run_id, &ok_text(&fence("收尾。", r#"{"action":"reply","message":"先到这里"}"#))).unwrap();
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
        // 放弃后新指令读取新设置。
        begin_user_instruction(&conn, &project_id, "再来一次").unwrap();
        let fresh = advance(&conn, &project_id).unwrap();
        assert_eq!(fresh[0].limits, loose.limits);
    }

    #[test]
    fn instructions_started_before_limits_existed_keep_the_original_defaults() {
        use crate::runtime_settings::{self, RuntimeLimits, RuntimeSettings};
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        // 模拟升级前已经跑过的指令：有回合数，快照里没有护栏。
        conn.execute("UPDATE instructions SET turn_count = 29, context_snapshot_json = '{}' WHERE project_id = ?1", [&project_id]).unwrap();
        runtime_settings::save(&conn, &RuntimeSettings { assistant_cli: None,
            limits: RuntimeLimits { turns_per_instruction: 5, ..RuntimeLimits::default() } }).unwrap();
        let turn = advance(&conn, &project_id).unwrap();
        assert_eq!(turn.len(), 1, "29+1 没有超过原默认的 30 回合");
        assert_eq!(turn[0].limits, RuntimeLimits::default());
        apply_outcome(&conn, &turn[0].run_id, &ok_text(&fence("讨论。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert!(waiting.wait_reason.as_deref().unwrap().contains("30 回合上限"), "{:?}", waiting.wait_reason);
    }

    #[test]
    fn discuss_reserves_member_turns_and_round_three_must_assign_or_reply() {
        let (conn, project_id, _) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let mut leader = advance(&conn, &project_id).unwrap();
        for round in 1..=3 {
            apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("继续讨论。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#))).unwrap();
            let members = advance(&conn, &project_id).unwrap();
            assert_eq!(members.len(), 2, "第 {round} 轮应同时启动两名成员");
            assert_eq!(members[0].message_bound, members[1].message_bound);
            assert!(members[0].prompt.contains(&format!("消息上界：{}", members[0].message_bound)));
            assert!(members[1].prompt.contains(&format!("消息上界：{}", members[0].message_bound)));
            assert!(members[0].prompt.contains("登录校验") && members[1].prompt.contains("登录校验"));
            assert_eq!(turn_count(&conn, &project_id), round * 3);
            let fresh = format!("第{round}轮成员甲刚写完");
            apply_outcome(&conn, &members[0].run_id, &ok_text(&fresh)).unwrap();
            assert!(!members[1].prompt.contains(&fresh), "后启动的成员不应看到本轮另一位刚写的发言");
            apply_outcome(&conn, &members[1].run_id, &ok_text("成员乙的发言")).unwrap();
            leader = advance(&conn, &project_id).unwrap();
            assert_eq!(leader.len(), 1);
            if round == 3 {
                assert!(leader[0].prompt.contains("必须") && leader[0].prompt.contains("assign") && leader[0].prompt.contains("reply"));
            }
        }
    }

    #[test]
    fn assign_executes_in_order_and_rework_does_not_revive_cancelled_tasks() {
        let (conn, project_id, _) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分三步。", r#"{"action":"assign","decision":"分三步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"},{"to":"测试","title":"第三步","detail":"做第三步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();

        let first = advance(&conn, &project_id).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].mode, "execute");
        assert!(first[0].prompt.contains("第一步"));
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一步完成")).unwrap();

        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("第二步"));
        apply_outcome(&conn, &second[0].run_id, &failed_text("第二步失败")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[1].status, "failed");
        assert_eq!(tasks[2].status, "cancelled");

        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains(&tasks[1].id) && review[0].prompt.contains("第二步"));
        let rework = format!(r#"{{"action":"rework","task_id":"{}","feedback":"重做第二步"}}"#, tasks[1].id);
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("打回。", &rework))).unwrap();
        let retried = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(retried[1].rework_count, 1);
        assert_eq!(retried[2].status, "cancelled");
        let again = advance(&conn, &project_id).unwrap();
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].run_id, second[0].run_id);
        assert!(again[0].prompt.contains("第二步"));
        apply_outcome(&conn, &again[0].run_id, &ok_text("第二步改完")).unwrap();

        let review_again = advance(&conn, &project_id).unwrap();
        let replacement = format!(
            r#"{{"action":"assign","decision":"补上第三步","tasks":[{{"to":"测试","title":"替代第三步","detail":"重新做第三步","replaces_task_id":"{}"}}]}}"#,
            tasks[2].id
        );
        apply_outcome(&conn, &review_again[0].run_id, &ok_text(&fence("换一个任务。", &replacement))).unwrap();
        let replaced = instructions::get_task(&conn, &tasks[2].id).unwrap();
        assert_eq!(replaced.status, "cancelled");
        assert!(replaced.superseded_by_task_id.is_some());
        let follow = advance(&conn, &project_id).unwrap();
        assert!(follow[0].prompt.contains("替代第三步"));
        apply_outcome(&conn, &follow[0].run_id, &ok_text("替代完成")).unwrap();
        let closing = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &closing[0].run_id, &ok_text(&fence("可以交付。", r#"{"action":"reply","message":"交付"}"#))).unwrap();
        let systems: Vec<_> = messages::list(&conn, &project_id, None, 50).unwrap().into_iter().filter(|message| message.kind == "system").collect();
        assert!(systems.iter().all(|message| !message.content.contains("第三步")));
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
    }

    /// 走到执行阶段并返回第一个执行回合。
    fn assign_one(conn: &rusqlite::Connection, project_id: &str) -> TurnSpec {
        let leader = advance(conn, project_id).unwrap().remove(0);
        let assign = fence("开工。", r#"{"action":"assign","decision":"做校验","tasks":[{"to":"前端","title":"校验","detail":"做校验"}]}"#);
        apply_outcome(conn, &leader.run_id, &ok_text(&assign)).unwrap();
        advance(conn, project_id).unwrap().remove(0)
    }

    #[test]
    fn elevated_claude_session_does_not_replace_the_members_normal_session() {
        let (conn, project_id, roster) = setup(&["前端"]);
        let member_id = &roster[1].id;
        conn.execute("UPDATE agents SET execution_permission='acceptEdits' WHERE id=?1", [member_id]).unwrap();
        start_team(&conn, &project_id);
        let normal = assign_one(&conn, &project_id);
        let denied = RunOutcome { session_id: Some("普通会话".into()), ..denied_text("受阻", "Access is denied") };
        apply_outcome(&conn, &normal.run_id, &denied).unwrap();
        let before = agents::get(&conn, member_id).unwrap();
        assert_eq!(before.session_id.as_deref(), Some("普通会话"));
        authorize_blocked_task(&conn, normal.task_id.as_deref().unwrap()).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        assert!(retry.prompt.contains("# 恢复包"));
        let elevated = RunOutcome { session_id: Some("授权会话".into()), ..ok_text("授权后成功") };
        apply_outcome(&conn, &retry.run_id, &elevated).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &retry.run_id).unwrap().session_id.as_deref(), Some("授权会话"));
        assert_eq!(agents::get(&conn, member_id).unwrap(), before);
    }

    #[test]
    fn denial_without_preauthorization_blocks_the_task_and_waits_for_the_user() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("已经改完文件", "git commit：Permission denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert!(instruction.wait_reason.as_deref().unwrap().contains("权限受阻"));
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let system_messages: Vec<_> = messages::list(&conn, &project_id, None, 100).unwrap()
            .into_iter().filter(|message| message.kind == "system").collect();
        assert!(system_messages.iter().any(|message| message.content.contains("权限受阻") && message.content.contains("授权")));
        // 受阻不是失败：同批未开始的任务不被取消，授权后还能继续。
    }

    #[test]
    fn preauthorized_denial_retries_once_with_elevation_then_completes() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        assert!(!exec.elevated);
        apply_outcome(&conn, &exec.run_id, &denied_text("改完文件但提交失败", "git commit：Permission denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "running");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "pending");

        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        assert!(retry.prompt.contains("# 权限提权") && retry.prompt.contains("Permission denied"));
        apply_outcome(&conn, &retry.run_id, &ok_text("这次提交成功")).unwrap();

        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "done");
        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains("这次提交成功"));
    }

    #[test]
    fn second_denial_after_elevation_blocks_instead_of_looping() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("第一次被拒", "git commit：Permission denied")).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &denied_text("提权后仍被拒", "git commit：Access is denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    #[test]
    fn user_authorization_on_blocked_task_schedules_one_elevated_retry() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("提交失败", "git commit：Permission denied")).unwrap();
        let task = instructions::list_tasks(&conn, &instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id)
            .unwrap().remove(0);
        assert_eq!(task.status, "blocked");

        let instruction = authorize_blocked_task(&conn, &task.id).unwrap();
        assert_eq!(instruction.status, "running");
        assert!(!instruction.elevated_allowed, "手动授权只对这次重试有效，不能打开常驻开关");
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "pending");
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &ok_text("授权后提交成功")).unwrap();
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "done");
    }

    #[test]
    fn blocked_task_authorization_is_refused_when_the_turn_budget_is_spent() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("提交失败", "git commit：Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let task = instructions::list_tasks(&conn, &instruction.id).unwrap().remove(0);
        assert_eq!(task.status, "blocked");

        conn.execute("UPDATE instructions SET turn_count = 30 WHERE id = ?1", [&instruction.id]).unwrap();
        let capped = authorize_blocked_task(&conn, &task.id).unwrap_err();
        assert!(capped.to_string().contains("回合上限"), "{capped}");
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "blocked");

        // 额度没用完时授权照常可用，守卫不能写死。
        conn.execute("UPDATE instructions SET turn_count = 1 WHERE id = ?1", [&instruction.id]).unwrap();
        authorize_blocked_task(&conn, &task.id).unwrap();
    }

    #[test]
    fn manual_authorization_does_not_cover_later_tasks() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader.run_id, &ok_text(&assign)).unwrap();

        let first = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &first.run_id, &denied_text("第一步被拒", "git commit：Permission denied")).unwrap();
        let tasks = instructions::list_tasks(&conn, &instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert_eq!(tasks[1].status, "pending");
        authorize_blocked_task(&conn, &tasks[0].id).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &ok_text("第一步完成")).unwrap();

        // 第二步仍按标准档位运行；再次被拒时只能等用户授权，不继承第一次的手动授权。
        let second = advance(&conn, &project_id).unwrap().remove(0);
        assert!(!second.elevated);
        apply_outcome(&conn, &second.run_id, &denied_text("第二步被拒", "git commit：Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[1].status, "blocked");
    }

    #[test]
    fn member_reported_denial_is_treated_as_blocked() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &ok_text("改了文件。\n受阻：git commit｜Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert_eq!(instructions::list_tasks(&conn, &instruction.id).unwrap()[0].status, "blocked");
    }

    #[test]
    fn member_reported_denial_never_triggers_automatic_elevation() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &ok_text("改了文件。\n受阻：git commit｜Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user", "成员报告的受阻不能自己换来高权限");
        assert_eq!(instructions::list_tasks(&conn, &instruction.id).unwrap()[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    /// 给运行写入可区分的模型值，返回期望的 model_info。
    fn tag_run(conn: &rusqlite::Connection, run_id: &str, tag: &str) -> Option<messages::ModelInfo> {
        let (requested, reported) = (format!("请求-{tag}"), format!("报告-{tag}"));
        conn.execute("UPDATE runs SET requested_model = ?1, reported_model = ?2 WHERE id = ?3", rusqlite::params![requested, reported, run_id]).unwrap();
        Some(messages::ModelInfo { requested_model: Some(requested), reported_model: Some(reported), run_status: Some("ok".into()) })
    }

    fn infos_of(conn: &rusqlite::Connection, project_id: &str, kind: &str) -> Vec<Option<messages::ModelInfo>> {
        messages::list(conn, project_id, None, 100).unwrap().into_iter().filter(|message| message.kind == kind).map(|message| message.model_info).collect()
    }

    #[test]
    fn member_messages_link_to_the_run_that_produced_them_and_others_do_not() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        // 讨论：组长发言与成员发言各链接到自己的运行。
        let leader = advance(&conn, &project_id).unwrap();
        let leader_info = tag_run(&conn, &leader[0].run_id, "组长讨论");
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("先讨论。", r#"{"action":"discuss","to":["前端"],"topic":"校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let member_info = tag_run(&conn, &members[0].run_id, "成员讨论");
        apply_outcome(&conn, &members[0].run_id, &ok_text("成员的看法")).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![leader_info, member_info]);

        // 派工：决议消息与组长发言链接到本次组长运行；执行报告链接到执行运行。
        let leader = advance(&conn, &project_id).unwrap();
        let decide_info = tag_run(&conn, &leader[0].run_id, "组长派工");
        let assign = fence("开工。", r#"{"action":"assign","decision":"先做校验","tasks":[{"to":"前端","title":"校验","detail":"做校验"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "decision"), vec![decide_info.clone()]);
        let exec = advance(&conn, &project_id).unwrap();
        let exec_info = tag_run(&conn, &exec[0].run_id, "成员执行");
        apply_outcome(&conn, &exec[0].run_id, &ok_text("校验做完了")).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "report"), vec![exec_info]);

        // 用户消息与系统消息不链接。
        for message in messages::list(&conn, &project_id, None, 100).unwrap() {
            if message.sender_type != "agent" {
                assert_eq!(message.model_info, None, "{} 消息不应链接运行", message.sender_type);
            }
        }
    }

    #[test]
    fn replayed_decision_links_to_the_leader_run_that_was_parked() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let parked_info = tag_run(&conn, &leader[0].run_id, "被暂存的组长回合");
        queue_user_text(&conn, &project_id, "不要派工").unwrap();
        let assign = fence("先派工。", r#"{"action":"assign","decision":"先做接口","tasks":[{"to":"前端","title":"接口","detail":"做接口"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![parked_info.clone()]);
        let review = advance(&conn, &project_id).unwrap();
        let review_info = tag_run(&conn, &review[0].run_id, "干预回合");
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence(
            "按原计划。",
            r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        // 重放出来的决议是被暂存那一回合的产物，不是干预回合的。
        assert_eq!(infos_of(&conn, &project_id, "decision"), vec![parked_info.clone()]);
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![parked_info, review_info]);
    }

    #[test]
    fn the_31st_attempt_waits_and_a_failed_launch_keeps_the_reserved_count() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        fail_launch(&conn, &specs[0].run_id, "进程没有启动").unwrap();
        assert_eq!(turn_count(&conn, &project_id), 1);
        let status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&specs[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(status, "failed");
        let next = advance(&conn, &project_id).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 2);
        fail_launch(&conn, &next[0].run_id, "第二次也没有启动").unwrap();

        conn.execute("UPDATE instructions SET turn_count = 30 WHERE project_id = ?1", [&project_id]).unwrap();
        let stopped = advance(&conn, &project_id).unwrap();
        assert!(stopped.is_empty());
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.turn_count, 30);
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");

        let capped_notices = || -> Vec<String> {
            messages::list(&conn, &project_id, None, 50).unwrap().into_iter()
                .filter(|message| message.kind == "system" && message.content.contains("回合上限"))
                .map(|message| message.content).collect()
        };
        let notices = capped_notices();
        assert_eq!(notices.len(), 1, "到达上限只写一条系统消息：{notices:?}");
        assert!(notices[0].contains("放弃本条指令并发送新指令"), "{}", notices[0]);
        assert!(notices[0].contains("运行设置"), "{}", notices[0]);
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(capped_notices().len(), 1, "重复调度不能重复写系统消息");

        let supplement = resume_instruction(&conn, &waiting.id, "supplement", Some("再补一句")).unwrap_err();
        assert!(supplement.to_string().contains("补充也不会增加额度"), "{supplement}");
        assert!(instructions::list_inputs(&conn, &waiting.id).unwrap().is_empty(), "被拒的补充不能留在队列里");
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "waiting_user");
    }

    #[test]
    fn running_messages_queue_without_cancelling_the_current_run() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "补充一句：先看错误文案").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先把按钮文案改掉").unwrap();
        let status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&specs[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(status, "running");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let inputs = instructions::list_inputs(&conn, &specs[0].instruction_id).unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].kind, "supplement");
        assert_eq!(inputs[0].status, "queued");
        assert!(inputs[0].target_agent_id.is_none());
        assert_eq!(inputs[1].kind, "direct");
        assert_eq!(inputs[1].target_agent_id.as_deref(), Some(agents[1].id.as_str()));
    }

    #[test]
    fn boundary_handles_supplement_then_mention_before_resuming_the_batch() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "补充：标题要短").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先改按钮").unwrap();
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一步完成")).unwrap();

        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(intervention.len(), 1);
        assert!(intervention[0].prompt.contains("标题要短"));
        let tasks = instructions::list_tasks(&conn, &first[0].instruction_id).unwrap();
        assert_eq!(tasks[1].status, "pending");
        assert_ne!(intervention[0].task_id.as_deref(), Some(tasks[1].id.as_str()));
        apply_outcome(&conn, &intervention[0].run_id, &ok_text(&fence(
            "先处理插话。",
            r#"{"action":"reply","disposition":"continue","message":"继续原任务"}"#,
        ))).unwrap();

        let mention = advance(&conn, &project_id).unwrap();
        assert_eq!(mention.len(), 1);
        assert_eq!(mention[0].agent_id, agents[1].id);
        assert_eq!(mention[0].mode, "execute");
        assert!(mention[0].task_id.is_none());
        assert!(mention[0].prompt.contains("先改按钮"));
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "pending");
        apply_outcome(&conn, &mention[0].run_id, &ok_text("按钮已改")).unwrap();

        let after_mention = advance(&conn, &project_id).unwrap();
        assert!(after_mention[0].prompt.contains("按钮已改"));
        apply_outcome(&conn, &after_mention[0].run_id, &ok_text(&fence(
            "点名已经做完。",
            r#"{"action":"reply","disposition":"continue","message":"回到原批次"}"#,
        ))).unwrap();
        let second = advance(&conn, &project_id).unwrap();
        assert_eq!(second[0].task_id.as_deref(), Some(tasks[1].id.as_str()));
        assert!(second[0].prompt.contains("第二步"));
    }

    #[test]
    fn queued_input_stashes_the_leader_action_until_continue() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "不要派工").unwrap();
        let assign = fence("先派工。", r#"{"action":"assign","decision":"先做接口","tasks":[{"to":"前端","title":"接口","detail":"做接口"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let parked = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(parked.phase, "intervention");
        assert!(instructions::list_tasks(&conn, &parked.id).unwrap().is_empty());
        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains("不要派工"));
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence(
            "按原计划。",
            r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        let restored = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(restored.phase, "execute");
        assert_eq!(instructions::list_tasks(&conn, &restored.id).unwrap().len(), 1);
    }

    fn discussion_with_queued_supplement(conn: &Connection, project_id: &str, mention: bool) -> TurnSpec {
        start_team(conn, project_id);
        let leader = advance(conn, project_id).unwrap().remove(0);
        apply_outcome(conn, &leader.run_id, &ok_text(&fence(
            "先讨论。", r#"{"action":"discuss","to":["前端"],"topic":"确认文件交付边界"}"#,
        ))).unwrap();
        let discussion = advance(conn, project_id).unwrap().remove(0);
        queue_user_text(conn, project_id, "补充：只写指定一行").unwrap();
        if mention {
            queue_user_text(conn, project_id, "@前端 只确认会核对字节，不要修改文件").unwrap();
        }
        apply_outcome(conn, &discussion.run_id, &ok_text("边界已确认")).unwrap();
        let intervention = advance(conn, project_id).unwrap().remove(0);
        assert_eq!(instructions::get(conn, &intervention.instruction_id).unwrap().resume_phase.as_deref(), Some("decide"));
        intervention
    }

    #[test]
    fn consecutive_interventions_replace_then_mention_executes_the_original_task() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let intervention = discussion_with_queued_supplement(&conn, &project_id, true);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "按补充条件派工。",
            r#"{"action":"assign","disposition":"replace","decision":"创建文件并自检","tasks":[{"to":"前端","title":"唯一交付任务","detail":"创建文件并核对字节"}]}"#,
        ))).unwrap();
        let tasks = instructions::list_tasks(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(tasks.len(), 1);
        let task_id = tasks[0].id.clone();

        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(mention.agent_id, agents[1].id);
        assert!(mention.task_id.is_none());
        apply_outcome(&conn, &mention.run_id, &ok_text("会按字节核对，未修改文件")).unwrap();
        let after_mention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &after_mention.run_id, &ok_text(&fence(
            "点名已处理，执行刚才的派工。",
            r#"{"action":"reply","disposition":"continue","message":"继续原任务"}"#,
        ))).unwrap();

        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(execution.task_id.as_deref(), Some(task_id.as_str()), "点名后必须执行已派工任务，不能回到裁定再次派工");
        assert_eq!(execution.mode, "execute");
        apply_outcome(&conn, &execution.run_id, &ok_text("文件已创建并核对")).unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &review.run_id, &ok_text(&fence(
            "验收完成。", r#"{"action":"reply","message":"交付完成"}"#,
        ))).unwrap();
        let tasks = instructions::list_tasks(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(tasks.len(), 1, "连续干预不能产生重复批次");
        assert_eq!(tasks[0].id, task_id);
        assert_eq!(tasks[0].status, "done");
        assert_eq!(instructions::get(&conn, &intervention.instruction_id).unwrap().status, "completed");
    }

    #[test]
    fn consecutive_interventions_replacement_does_not_pollute_later_review() {
        let (conn, project_id, _) = setup(&["前端"]);
        let intervention = discussion_with_queued_supplement(&conn, &project_id, false);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "按补充条件派工。",
            r#"{"action":"assign","disposition":"replace","decision":"创建文件并自检","tasks":[{"to":"前端","title":"唯一交付任务","detail":"创建文件并核对字节"}]}"#,
        ))).unwrap();
        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert!(execution.task_id.is_some());
        queue_user_text(&conn, &project_id, "补充：验收时说明实际字节数").unwrap();
        apply_outcome(&conn, &execution.run_id, &ok_text("文件已创建并核对")).unwrap();
        let before_review = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &before_review.run_id, &ok_text(&fence(
            "补充已记录，接着验收。",
            r#"{"action":"reply","disposition":"continue","message":"继续验收"}"#,
        ))).unwrap();

        let restored = instructions::get(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(restored.phase, "review", "替换批次的旧阶段不能污染任务完成后的验收边界");
        assert!(restored.resume_phase.is_none());
        let review = advance(&conn, &project_id).unwrap().remove(0);
        assert!(review.task_id.is_none());
        assert_eq!(instructions::list_tasks(&conn, &restored.id).unwrap().len(), 1);
    }

    #[test]
    fn consecutive_interventions_mention_keeps_a_stashed_assignment() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "补充：只写指定文件").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先确认边界").unwrap();
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "创建指定文件。",
            r#"{"action":"assign","decision":"只写指定文件","tasks":[{"to":"前端","title":"创建文件","detail":"写入后自检"}]}"#,
        ))).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "继续原派工。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert!(mention.task_id.is_none());
        assert!(instructions::list_tasks(&conn, &leader.instruction_id).unwrap().is_empty());
        let parked = instructions::get(&conn, &leader.instruction_id).unwrap();
        let snapshot = load_snapshot(&parked.context_snapshot_json).unwrap();
        assert_eq!(snapshot.stashed_run_id.as_deref(), Some(leader.run_id.as_str()));
        assert_eq!(snapshot.stashed_phase.as_deref(), Some("triage"));
        apply_outcome(&conn, &mention.run_id, &ok_text("边界已确认")).unwrap();
        let after_mention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &after_mention.run_id, &ok_text(&fence(
            "点名完成，应用暂存派工。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();

        let restored = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!(restored.phase, "execute");
        assert!(restored.resume_phase.is_none());
        let tasks = instructions::list_tasks(&conn, &restored.id).unwrap();
        assert_eq!(tasks.len(), 1, "暂存派工只应用一次");
        let decision_run_id: Option<String> = conn.query_row(
            "SELECT run_id FROM messages WHERE id = ?1", [tasks[0].instruction_message_id.unwrap()], |row| row.get(0),
        ).unwrap();
        assert_eq!(decision_run_id.as_deref(), Some(leader.run_id.as_str()));
        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(execution.task_id.as_deref(), Some(tasks[0].id.as_str()));
    }

    #[test]
    fn consecutive_interventions_mention_keeps_a_stashed_review_reply() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let execution = assign_one(&conn, &project_id);
        apply_outcome(&conn, &execution.run_id, &ok_text("任务完成")).unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "@前端 只确认没有遗留文件").unwrap();
        apply_outcome(&conn, &review.run_id, &ok_text(&fence(
            "文件已核验，交付完成。", r#"{"action":"reply","message":"交付完成"}"#,
        ))).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert!(mention.task_id.is_none());
        let parked = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(load_snapshot(&parked.context_snapshot_json).unwrap().stashed_phase.as_deref(), Some("review"));
        apply_outcome(&conn, &mention.run_id, &ok_text("没有遗留文件")).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "确认无遗留，继续交付。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();

        let completed = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(completed.status, "completed");
        assert!(completed.resume_phase.is_none());
        assert_eq!(instructions::list_tasks(&conn, &completed.id).unwrap().len(), 1);
        assert!(advance(&conn, &project_id).unwrap().is_empty(), "暂存验收答复应直接收尾，不再执行或另起组长回合");
    }

    #[test]
    fn stop_cancels_generation_tasks_and_queue() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "先别继续").unwrap();
        let stopped = stop_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(stopped.status, "waiting_user");
        assert!(stopped.wait_reason.unwrap_or_default().contains("部分文件"));
        let tasks = instructions::list_tasks(&conn, &stopped.id).unwrap();
        assert_eq!(tasks[0].status, "cancelled");
        assert_eq!(tasks[1].status, "cancelled");
        assert!(instructions::list_inputs(&conn, &stopped.id).unwrap().iter().all(|input| input.status == "cancelled"));
        let run_status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&first[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(run_status, "cancelled");
        assert!(apply_outcome(&conn, &first[0].run_id, &ok_text("迟到的完成")).is_err());
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        let systems = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(systems.iter().any(|message| message.kind == "system" && message.content.contains("部分文件")));
        let _ = agents;
    }

    #[test]
    fn waiting_message_abandons_the_old_instruction_with_the_new_one() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        conn.execute("UPDATE instructions SET status = 'waiting_user' WHERE id = ?1", [&old.id]).unwrap();
        conn.execute(
            "INSERT INTO instruction_inputs (id, instruction_id, message_id, kind, status, created_at) VALUES ('queued-old', ?1, ?2, 'supplement', 'queued', 1)",
            rusqlite::params![old.id, old.source_message_id],
        ).unwrap();
        let new = begin_user_instruction(&conn, &project_id, "重新做登录校验").unwrap();
        assert_eq!(instructions::get(&conn, &old.id).unwrap().status, "abandoned");
        assert_eq!(new.status, "running");
        assert_eq!(new.kind, "team");
        assert_eq!(new.phase, "triage");
        assert_ne!(new.id, old.id);
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id, new.id);
        let queued: String = conn.query_row("SELECT status FROM instruction_inputs WHERE id = 'queued-old'", [], |row| row.get(0)).unwrap();
        assert_eq!(queued, "cancelled");
        assert!(begin_user_instruction(&conn, &project_id, "不该再开一条").is_err());
        assert_eq!(instructions::get(&conn, &new.id).unwrap().status, "running");
    }

    #[test]
    fn resume_retries_replayable_phase_and_supplement_or_abandon() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        fail_launch(&conn, &first[0].run_id, "进程没有启动").unwrap();
        stop_instruction(&conn, &project_id).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let turns = waiting.turn_count;
        assert_eq!(waiting.phase, "triage");
        let retried = resume_instruction(&conn, &waiting.id, "retry", None).unwrap();
        assert_eq!(retried.status, "running");
        assert_eq!(retried.turn_count, turns);
        assert_eq!(retried.discuss_rounds, waiting.discuss_rounds);
        conn.execute("UPDATE instructions SET status = 'waiting_user', turn_count = 30 WHERE id = ?1", [&waiting.id]).unwrap();
        let capped = resume_instruction(&conn, &waiting.id, "retry", None).unwrap_err();
        assert!(capped.to_string().contains("30") || capped.to_string().contains("重试"));
        let capped_supplement = resume_instruction(&conn, &waiting.id, "supplement", Some("继续")).unwrap_err();
        assert!(capped_supplement.to_string().contains("回合上限"), "{capped_supplement}");
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().turn_count, 30);
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "waiting_user");

        conn.execute("UPDATE instructions SET phase = 'execute', status = 'waiting_user', turn_count = 4 WHERE id = ?1", [&waiting.id]).unwrap();
        instructions::insert_batch(&conn, &waiting.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "已失败".into(), detail: "细节".into(), replaces_task_id: None , deliverables: None},
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "被取消".into(), detail: "细节".into(), replaces_task_id: None , deliverables: None},
        ]).unwrap();
        let tasks = instructions::list_tasks(&conn, &waiting.id).unwrap();
        conn.execute("UPDATE tasks SET status = 'failed' WHERE id = ?1", [&tasks[0].id]).unwrap();
        conn.execute("UPDATE tasks SET status = 'cancelled' WHERE id = ?1", [&tasks[1].id]).unwrap();
        assert!(resume_instruction(&conn, &waiting.id, "retry", None).is_err());
        assert!(resume_instruction(&conn, &waiting.id, "supplement", Some("   ")).is_err());
        let supplemented = resume_instruction(&conn, &waiting.id, "supplement", Some("改用别的方案")).unwrap();
        assert_eq!(supplemented.status, "running");
        assert_eq!(supplemented.phase, "intervention");
        assert_eq!(supplemented.turn_count, 4);
        assert_eq!(instructions::get_task(&conn, &tasks[0].id).unwrap().status, "failed");
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "cancelled");
        let prompt = advance(&conn, &project_id).unwrap();
        assert!(prompt[0].prompt.contains("改用别的方案"));

        conn.execute("UPDATE instructions SET status = 'waiting_user' WHERE id = ?1", [&waiting.id]).unwrap();
        let abandoned = resume_instruction(&conn, &waiting.id, "abandon", None).unwrap();
        assert_eq!(abandoned.status, "abandoned");
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "cancelled");
    }

    #[test]
    fn idle_direct_completes_without_the_leader() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let message = messages::insert(&conn, &project_id, "user", None, "chat", "@前端 改按钮文案").unwrap();
        let instruction = open_direct_instruction(&conn, &project_id, message.id, &agents[1].id).unwrap();
        assert_eq!(instruction.kind, "direct");
        assert_eq!(instruction.phase, "direct");
        assert_eq!(instruction.target_agent_id.as_deref(), Some(agents[1].id.as_str()));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let runs: i64 = conn.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0)).unwrap();
        assert_eq!(runs, 0);
        finish_direct_instruction(&conn, &instruction.id, true).unwrap();
        assert_eq!(instructions::get(&conn, &instruction.id).unwrap().status, "completed");
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
    }
    #[test]
    fn team_turn_usage_is_stored_and_serves_as_the_next_baseline() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        let mut outcome = ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#));
        outcome.usage = Some(crate::adapters::Usage {
            input_tokens: Some(12), output_tokens: Some(3),
            raw_usage: Some(serde_json::json!({"input_tokens": 12, "output_tokens": 3})),
            ..Default::default()
        });
        apply_outcome(&conn, &specs[0].run_id, &outcome).unwrap();
        let run = crate::store::runs::get(&conn, &specs[0].run_id).unwrap();
        let stored: serde_json::Value = serde_json::from_str(run.usage_json.as_deref().expect("团队回合应保存用量")).unwrap();
        assert_eq!(stored["inputTokens"], 12);
        assert_eq!(stored["outputTokens"], 3);
        assert!(stored["costUsd"].is_null());
        let baseline = crate::store::runs::latest_usage(&conn, &agents[0].id, "session").unwrap().unwrap();
        assert_eq!(baseline["rawUsage"]["output_tokens"], 3);
    }

    #[test]
    fn team_turn_without_usage_leaves_the_column_empty() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &specs[0].run_id, &ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#))).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &specs[0].run_id).unwrap().usage_json, None);
    }

    fn next_team(conn: &rusqlite::Connection, project_id: &str, text: &str) {
        let message = messages::insert(conn, project_id, "user", None, "instruction", text).unwrap();
        instructions::insert_instruction(conn, project_id, message.id, "team", None, "triage").unwrap();
    }

    #[test]
    fn failed_turn_keeps_the_cursor_and_success_uses_the_prompt_bound() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let before = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id;
        apply_outcome(&conn, &first[0].run_id, &failed_text("做到一半")).unwrap();
        let member = agents::get(&conn, &agents[1].id).unwrap();
        assert_eq!(member.last_seen_message_id, before, "失败回合不推进游标");
        assert_eq!(member.session_id.as_deref(), Some("session"), "已经建立的会话仍要记住");

        let review = advance(&conn, &project_id).unwrap();
        let task_id = instructions::list_tasks(&conn, &first[0].instruction_id).unwrap()[0].id.clone();
        let rework = format!(r#"{{"action":"rework","task_id":"{task_id}","feedback":"重做"}}"#);
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("打回。", &rework))).unwrap();
        let again = advance(&conn, &project_id).unwrap();
        let late = messages::insert(&conn, &project_id, "user", None, "chat", "回合进行中才到的消息").unwrap();
        apply_outcome(&conn, &again[0].run_id, &ok_text("做完了")).unwrap();
        let cursor = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id.unwrap();
        assert_eq!(cursor, again[0].message_bound, "游标取构建提示词时的上界");
        assert!(cursor < late.id, "回合进行中到达的消息留给下一回合");
    }

    #[test]
    fn edited_persona_reaches_an_existing_session_and_mid_run_edits_stay_pending() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let reply = || ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#));
        let edit = |text: &str| agents::update(&conn, &agents[0].id, &NewAgent {
            name: "组长".into(), role: "管理".into(), persona: PERSONA.replace("本人风格", text),
            cli: "claude".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(first[0].prompt.contains("# 本人完整人设"), "首个回合用开场");
        apply_outcome(&conn, &first[0].run_id, &reply()).unwrap();
        assert!(!agents::get(&conn, &agents[0].id).unwrap().persona_dirty);

        edit("先问清楚再动手");
        next_team(&conn, &project_id, "第二条指令");
        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("已更新的人设") && second[0].prompt.contains("先问清楚再动手"));
        assert!(!second[0].prompt.contains("# 本人完整人设"), "已有会话不重发开场");
        edit("回合进行中又改了一次");
        apply_outcome(&conn, &second[0].run_id, &reply()).unwrap();
        assert!(agents::get(&conn, &agents[0].id).unwrap().persona_dirty, "回合进行中的修改不能被这次回合确认掉");

        next_team(&conn, &project_id, "第三条指令");
        let third = advance(&conn, &project_id).unwrap();
        assert!(third[0].prompt.contains("回合进行中又改了一次"));
        apply_outcome(&conn, &third[0].run_id, &reply()).unwrap();
        assert!(!agents::get(&conn, &agents[0].id).unwrap().persona_dirty);
        next_team(&conn, &project_id, "第四条指令");
        assert!(!advance(&conn, &project_id).unwrap()[0].prompt.contains("已更新的人设"), "送达之后不再重复");
    }

    #[test]
    fn prompts_carry_only_messages_after_the_agents_cursor() {
        let (conn, project_id, agents) = setup(&["前端"]);
        messages::insert(&conn, &project_id, "user", None, "chat", "很早的旧消息").unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(first[0].prompt.contains("很早的旧消息"), "游标为空的首个回合能看到历史");
        apply_outcome(&conn, &first[0].run_id, &ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#))).unwrap();

        messages::insert(&conn, &project_id, "user", None, "chat", "两条指令之间的新消息").unwrap();
        next_team(&conn, &project_id, "第二条指令");
        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("第二条指令"));
        assert!(second[0].prompt.contains("两条指令之间的新消息"));
        assert!(!second[0].prompt.contains("很早的旧消息"), "读过的消息不重复灌入");
        assert!(!second[0].prompt.contains("给登录加上校验"), "上一条指令的原文也已经读过");
        assert!(!second[0].prompt.contains("直接答复。"), "本人发的消息不回灌");

        // 另一位成员还没有参与过，游标为空：第一次参与时看到全部未读，不受组长游标影响。
        let discuss = fence("讨论一下。", r#"{"action":"discuss","to":["前端"],"topic":"怎么做"}"#);
        apply_outcome(&conn, &second[0].run_id, &ok_text(&discuss)).unwrap();
        let member = advance(&conn, &project_id).unwrap();
        assert_eq!(member[0].agent_id, agents[1].id);
        assert!(member[0].prompt.contains("很早的旧消息") && member[0].prompt.contains("讨论一下。"));
    }

    #[test]
    fn unread_is_capped_to_the_newest_two_hundred() {
        let (conn, project_id, agents) = setup(&["前端"]);
        for index in 0..205 {
            messages::insert(&conn, &project_id, "user", None, "chat", &format!("消息{index:03}")).unwrap();
        }
        let bound: i64 = conn.query_row("SELECT MAX(id) FROM messages", [], |row| row.get(0)).unwrap();
        let unread = unread_for(&conn, &project_id, &agents[0], bound).unwrap();
        assert_eq!(unread.len(), 200);
        assert_eq!(unread[0].content, "消息005");
        assert_eq!(unread[199].content, "消息204");
        assert!(unread.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert!(unread_for(&conn, &project_id, &agents[0], 0).unwrap().is_empty());
    }

    #[test]
    fn protocol_error_is_sent_back_once_and_a_corrected_reply_proceeds() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("我觉得可以直接做，但忘了写指令块")).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!((active.status.as_str(), active.phase.as_str(), active.turn_count), ("running", "triage", 1));
        let (status, error): (String, String) = conn.query_row("SELECT status, error FROM runs WHERE id = ?1", [&first[0].run_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(error.starts_with("自动补救：协议错误："), "{error}");
        assert!(messages::list(&conn, &project_id, None, 20).unwrap().iter().all(|m| !m.content.contains("忘了写指令块")), "第一次出错的原文不进群聊");

        let retry = advance(&conn, &project_id).unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 1, "协议纠错不占回合额度");
        assert!(retry[0].prompt.contains("# 协议纠错") && retry[0].prompt.contains(error.trim_start_matches("自动补救：协议错误：")));
        apply_outcome(&conn, &retry[0].run_id, &ok_text(&fence("补上了。", r#"{"action":"reply","message":"可以"}"#))).unwrap();
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());

        // 下一条指令重新有一次纠错额度。
        next_team(&conn, &project_id, "第二条指令");
        let again = advance(&conn, &project_id).unwrap();
        assert!(!again[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &again[0].run_id, &ok_text("又忘了")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "running");
    }

    #[test]
    fn protocol_correction_budget_is_separate_and_capped_per_instruction() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        // 占满 3 次纠错额度，再补一条成功运行，让下一次调度按普通回合处理。
        for index in 0..PROTOCOL_CORRECTIONS_PER_INSTRUCTION {
            conn.execute(
                "INSERT INTO runs (id, agent_id, mode, command, started_at, ended_at, status, error, instruction_id) \
                 VALUES (?1, ?2, 'discuss', '{}', 1, 2, 'failed', ?3, ?4)",
                params![format!("remedy-{index}"), agents[0].id, format!("{PROTOCOL_REMEDY}额度"), instruction.id],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO runs (id, agent_id, mode, command, started_at, ended_at, status, instruction_id) \
             VALUES ('last-ok', ?1, 'discuss', '{}', 3, 4, 'ok', ?2)",
            params![agents[0].id, instruction.id],
        ).unwrap();
        let run = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &run.run_id, &ok_text("又忘了协议")).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert!(waiting.wait_reason.as_deref().unwrap().contains("协议错误"), "{:?}", waiting.wait_reason);
        let stored = crate::store::runs::get(&conn, &run.run_id).unwrap();
        assert!(stored.error.unwrap().starts_with("协议错误："), "额度用完后不再标记为可纠错");
        assert!(messages::list(&conn, &project_id, None, 20).unwrap().iter()
            .any(|message| message.content.contains("协议纠错额度已用完")));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    #[test]
    fn second_protocol_error_shows_the_raw_text_and_waits_for_the_user() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一次没有指令块")).unwrap();
        let retry = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &retry[0].run_id, &ok_text("第二次还是没有指令块")).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert!(waiting.wait_reason.unwrap_or_default().contains("协议"));
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|m| m.sender_agent_id.as_deref() == Some(agents[0].id.as_str()) && m.content == "第二次还是没有指令块"), "重发后仍错，原文作为普通发言展示");
        assert!(stored.iter().any(|m| m.kind == "system" && m.content.contains("重发后仍然不符合指令协议")));
        assert!(advance(&conn, &project_id).unwrap().is_empty());

        // 用户点重试是新的逻辑回合，重新有一次纠错额度。
        let retried = resume_instruction(&conn, &waiting.id, "retry", None).unwrap();
        assert_eq!(retried.status, "running");
        let manual = advance(&conn, &project_id).unwrap();
        assert!(!manual[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &manual[0].run_id, &ok_text("第三次没有指令块")).unwrap();
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "running");
    }

    #[test]
    fn failed_discussion_member_is_recorded_as_silent_and_the_round_continues() {
        let (conn, project_id, agents) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论一下。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        assert_eq!(members.len(), 2);
        apply_outcome(&conn, &members[0].run_id, &failed_text("说到一半")).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(active.status, "running", "一个成员失败不让整条指令停下");
        assert_eq!(active.phase, "discuss", "还有成员没说完");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|m| m.kind == "system" && m.content.contains("前端 本轮未发言") && m.content.contains("执行失败")));
        assert!(stored.iter().all(|m| m.content != "说到一半"), "半截输出不当成发言");
        assert_eq!(agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id.unwrap_or(0), 0, "失败不推进游标");

        apply_outcome(&conn, &members[1].run_id, &ok_text("我的看法")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "decide");
        let decide = advance(&conn, &project_id).unwrap();
        assert_eq!(decide[0].agent_id, agents[0].id);
        assert!(decide[0].prompt.contains("前端 本轮未发言") && decide[0].prompt.contains("我的看法"));
    }

    #[test]
    fn a_round_where_everyone_fails_still_goes_to_the_leader() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论一下。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let mut timeout = failed_text("");
        timeout.status = "timeout".into();
        timeout.error = Some("CLI 长时间没有输出，已停止".into());
        apply_outcome(&conn, &members[0].run_id, &timeout).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!((active.status.as_str(), active.phase.as_str()), ("running", "decide"));
        assert!(advance(&conn, &project_id).unwrap()[0].prompt.contains("前端 本轮未发言：CLI 长时间没有输出"));
    }

    #[test]
    fn timed_out_leader_keeps_timeout_and_waits_without_advancing_the_cursor() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        let cursor = agents::get(&conn, &agents[0].id).unwrap().last_seen_message_id;
        let outcome = timed_out_text("");

        apply_outcome(&conn, &leader.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &leader.run_id).unwrap();
        assert_eq!(run.status, "timeout", "组长的回合超时不能改写成普通失败");
        assert_eq!(run.error, outcome.error);
        assert_eq!(run.exit_code, None);
        let waiting = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.wait_reason, outcome.error);
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(agents::get(&conn, &agents[0].id).unwrap().last_seen_message_id, cursor);
    }

    #[test]
    fn timed_out_discussion_member_keeps_timeout_while_other_members_continue() {
        let (conn, project_id, agents) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "先讨论。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#,
        ))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let cursor = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id;
        let outcome = timed_out_text("未完成的讨论");

        apply_outcome(&conn, &members[0].run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &members[0].run_id).unwrap();
        assert_eq!(run.status, "timeout", "讨论超时仍是超时，不能丢掉终态事实");
        assert_eq!(run.error, outcome.error);
        assert_eq!(crate::store::runs::get(&conn, &members[1].run_id).unwrap().status, "running");
        let current = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!((current.status.as_str(), current.phase.as_str()), ("running", "discuss"));
        assert_eq!(agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id, cursor);
        let stored = messages::list(&conn, &project_id, None, 50).unwrap();
        assert!(stored.iter().any(|message| message.kind == "system" && message.content.contains("前端 本轮未发言：回合超过总时长")));
        assert!(stored.iter().all(|message| message.content != "未完成的讨论"));

        apply_outcome(&conn, &members[1].run_id, &ok_text("测试的看法")).unwrap();
        assert_eq!(instructions::get(&conn, &leader.instruction_id).unwrap().phase, "decide");
    }

    #[test]
    fn timed_out_execution_keeps_timeout_and_fails_the_task_without_replaying_it() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#,
        ))).unwrap();
        let executing = advance(&conn, &project_id).unwrap().remove(0);
        let mut outcome = timed_out_text("第一步已有部分改动");
        outcome.denial = Some(crate::adapters::Denial {
            tool: "terminal".into(), detail: "权限不足".into(), source: crate::adapters::DenialSource::Adapter,
        });

        apply_outcome(&conn, &executing.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &executing.run_id).unwrap();
        assert_eq!(run.status, "timeout", "任务失败与回合超时必须分别记录");
        assert_eq!(run.error, outcome.error);
        let tasks = instructions::list_tasks(&conn, &executing.instruction_id).unwrap();
        assert_eq!(tasks[0].status, "failed");
        assert_eq!(tasks[1].status, "cancelled");
        let report = messages::get(&conn, tasks[0].report_message_id.unwrap()).unwrap();
        assert_eq!(report.content, "第一步已有部分改动");
        assert_eq!(report.model_info.unwrap().run_status.as_deref(), Some("timeout"));
        assert!(apply_outcome(&conn, &executing.run_id, &ok_text("迟到的完成")).is_err());
        assert_eq!(crate::store::runs::get(&conn, &executing.run_id).unwrap().status, "timeout");
        assert_eq!(instructions::get_task(&conn, &tasks[0].id).unwrap().status, "failed");
        let review = advance(&conn, &project_id).unwrap();
        assert_eq!(review.len(), 1);
        assert_eq!(review[0].mode, "discuss");
        assert!(review[0].task_id.is_none());
        assert!(review[0].prompt.contains("第一步已有部分改动"));
    }

    #[test]
    fn timed_out_queued_mention_keeps_timeout_and_returns_to_intervention() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let executing = assign_one(&conn, &project_id);
        queue_user_text(&conn, &project_id, "@前端 先检查按钮").unwrap();
        apply_outcome(&conn, &executing.run_id, &ok_text("原任务已完成")).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(mention.mode, "execute");
        assert_eq!(mention.agent_id, agents[1].id);
        assert!(mention.task_id.is_none());
        let outcome = timed_out_text("点名检查尚未完成");

        apply_outcome(&conn, &mention.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &mention.run_id).unwrap();
        assert_eq!(run.status, "timeout", "团队中的点名回合也必须保留超时状态");
        assert_eq!(run.error, outcome.error);
        let current = instructions::get(&conn, &mention.instruction_id).unwrap();
        assert_eq!((current.status.as_str(), current.phase.as_str()), ("running", "intervention"));
        let report = messages::list(&conn, &project_id, None, 50).unwrap().into_iter()
            .find(|message| message.content == "点名检查尚未完成").unwrap();
        assert_eq!(report.model_info.unwrap().run_status.as_deref(), Some("timeout"));
        let follow = advance(&conn, &project_id).unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].agent_id, agents[0].id);
        assert!(follow[0].prompt.contains("点名检查尚未完成"));
    }

    #[test]
    fn timed_out_result_cannot_overwrite_a_stopped_or_interrupted_run() {
        for status in ["cancelled", "interrupted"] {
            let (conn, project_id, _) = setup(&["前端"]);
            start_team(&conn, &project_id);
            let executing = assign_one(&conn, &project_id);
            if status == "cancelled" {
                stop_instruction(&conn, &project_id).unwrap();
            } else {
                crate::store::runs::finish(&conn, &executing.run_id, status, None, None, Some("应用被中断")).unwrap();
            }
            let before = crate::store::runs::get(&conn, &executing.run_id).unwrap();

            assert!(apply_outcome(&conn, &executing.run_id, &timed_out_text("迟到的超时结果")).is_err());

            assert_eq!(crate::store::runs::get(&conn, &executing.run_id).unwrap(), before);
            assert!(messages::list(&conn, &project_id, None, 50).unwrap().iter()
                .all(|message| message.content != "迟到的超时结果"));
        }
    }

    fn dead_session(session: &str) -> RunOutcome {
        RunOutcome {
            status: "failed".into(), session_id: Some(session.into()), final_text: String::new(),
            partial_text: String::new(), usage: None, exit_code: Some(1),
            error: Some(format!("No conversation found with session ID: {session}")),
            tool_seen: false, cleanup_complete: true, denial: None,
        }
    }

    #[test]
    fn dead_session_is_rebuilt_once_with_a_fresh_opening() {
        let (conn, project_id, agents) = setup(&["前端"]);
        agents::set_session(&conn, &agents[0].id, Some("old-session")).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(!first[0].prompt.contains("# 本人完整人设"), "已有会话的回合不带开场");

        let rebuilt = rebuild_turn(&conn, &first[0].run_id, &dead_session("old-session")).unwrap().expect("应当重建");
        assert_eq!(rebuilt.agent_id, agents[0].id);
        assert_eq!((rebuilt.mode.as_str(), rebuilt.task_id.as_deref()), ("discuss", None));
        assert_ne!(rebuilt.run_id, first[0].run_id);
        assert!(rebuilt.prompt.contains("# 本人完整人设") && rebuilt.prompt.contains("# 恢复包") && rebuilt.prompt.contains("组长研判"));
        assert_eq!(agents::get(&conn, &agents[0].id).unwrap().session_id, None);
        assert_eq!(turn_count(&conn, &project_id), 2, "重建的回合计入回合总数");
        let (status, error): (String, String) = conn.query_row("SELECT status, error FROM runs WHERE id = ?1", [&first[0].run_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(error.starts_with("自动补救："), "{error}");

        // 同一逻辑回合只补救一次：再失败就按普通失败处理，协议出错也不再重发。
        assert!(rebuild_turn(&conn, &rebuilt.run_id, &dead_session("old-session")).unwrap().is_none());
        apply_outcome(&conn, &rebuilt.run_id, &ok_text("重建之后忘了指令块")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "waiting_user");
    }

    #[test]
    fn rebuild_keeps_the_running_task_and_refuses_ordinary_failures() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("member-session")).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let task_id = first[0].task_id.clone().unwrap();

        let mut wrote = dead_session("member-session");
        wrote.tool_seen = true;
        assert!(rebuild_turn(&conn, &first[0].run_id, &wrote).unwrap().is_none(), "有过工具调用就不重建");
        let mut other = dead_session("member-session");
        other.error = Some("模型不存在".into());
        assert!(rebuild_turn(&conn, &first[0].run_id, &other).unwrap().is_none(), "不是会话错误就不重建");
        assert!(rebuild_turn(&conn, &first[0].run_id, &ok_text("成功")).unwrap().is_none());

        let rebuilt = rebuild_turn(&conn, &first[0].run_id, &dead_session("member-session")).unwrap().expect("应当重建");
        assert_eq!((rebuilt.mode.as_str(), rebuilt.task_id.as_deref()), ("execute", Some(task_id.as_str())));
        assert!(rebuilt.prompt.contains("第一步") && rebuilt.prompt.contains("# 恢复包"));
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "running", "任务没有被重复创建或改状态");
        apply_outcome(&conn, &rebuilt.run_id, &ok_text("第一步完成")).unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "done");
        assert!(rebuild_turn(&conn, &rebuilt.run_id, &dead_session("member-session")).unwrap().is_none(), "已结束的 run 不重建");
    }

    #[test]
    fn fail_launch_reverts_running_task_to_pending() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        let task_id = exec[0].task_id.clone().unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "running");

        fail_launch(&conn, &exec[0].run_id, "CLI 不可用").unwrap();
        assert_eq!(crate::store::runs::get(&conn, &exec[0].run_id).unwrap().status, "failed");
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "pending", "未真正启动的任务应退回 pending");
    }

    #[test]
    fn rebuild_turn_preserves_elevation_and_prompt_section() {
        let (conn, project_id, agents) = setup(&["前端"]);
        // 把成员改成 codex（isolated_elevation 为 false，会沿用旧会话，可触发死会话重建）
        conn.execute("UPDATE agents SET cli = 'codex', session_id = 'codex-thread-1' WHERE id = ?1", [&agents[1].id]).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"写文件","tasks":[{"to":"前端","title":"写配置","detail":"写入配置"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let task_id = first[0].task_id.clone().unwrap();
        // 首次受阻并等待授权
        let mut denied = ok_text("写入被沙箱拒绝");
        denied.denial = Some(crate::adapters::Denial {
            tool: "命令".into(), detail: "Permission denied".into(), source: crate::adapters::DenialSource::Adapter,
        });
        apply_outcome(&conn, &first[0].run_id, &denied).unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "blocked");
        authorize_blocked_task(&conn, &task_id).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("codex-thread-1")).unwrap();
        let elevated_turn = advance(&conn, &project_id).unwrap();
        assert!(elevated_turn[0].elevated, "授权后的回合应带 elevated=true");

        let rebuilt = rebuild_turn(&conn, &elevated_turn[0].run_id, &dead_session("codex-thread-1")).unwrap().expect("应重建提权回合");
        assert!(rebuilt.elevated, "重建后必须保留提权标志");
        assert!(rebuilt.prompt.contains("# 权限提权"), "重建提示词必须保留提权段落");
        let saved_elevated: bool = conn.query_row("SELECT elevated FROM runs WHERE id = ?1", [&rebuilt.run_id], |r| r.get(0)).unwrap();
        assert!(saved_elevated);
    }

    #[test]
    fn direct_instruction_intervention_continue_completes_instead_of_triage() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let msg = messages::insert(&conn, &project_id, "user", None, "chat", "@前端 帮我检查日志").unwrap();
        let inst = open_direct_instruction(&conn, &project_id, msg.id, &agents[1].id).unwrap();
        queue_user_text(&conn, &project_id, "顺便确认一下端口").unwrap();
        finish_direct_instruction(&conn, &inst.id, true).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().status, "running");

        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "intervention");
        let cont = fence("端口正常。", r#"{"action":"reply","disposition":"continue","message":"端口正常"}"#);
        apply_outcome(&conn, &intervention[0].run_id, &ok_text(&cont)).unwrap();
        let done = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(done.status, "completed", "直接点名干预后选 continue 应直接完成，不切入 triage");
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
    }

    #[test]
    fn reply_uses_message_when_speech_empty_and_rework_injects_feedback() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"写代码","tasks":[{"to":"前端","title":"写模块","detail":"实现模块"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        let task_id = exec[0].task_id.clone().unwrap();
        apply_outcome(&conn, &exec[0].run_id, &ok_text("已提交初版")).unwrap();
        let review = advance(&conn, &project_id).unwrap();
        let rework = fence("打回重做。", &format!(r#"{{"action":"rework","task_id":"{task_id}","feedback":"请补齐边界单测并修复空指针"}}"#));
        apply_outcome(&conn, &review[0].run_id, &ok_text(&rework)).unwrap();
        let second_exec = advance(&conn, &project_id).unwrap();
        assert!(second_exec[0].prompt.contains("# 返工意见"));
        assert!(second_exec[0].prompt.contains("请补齐边界单测并修复空指针"));

        apply_outcome(&conn, &second_exec[0].run_id, &ok_text("已补齐单测")).unwrap();
        let final_review = advance(&conn, &project_id).unwrap();
        // 围栏前无发言，仅在 JSON message 中给答复
        let reply_only = "```imates\n{\"action\":\"reply\",\"message\":\"全部交付验收通过\"}\n```";
        apply_outcome(&conn, &final_review[0].run_id, &ok_text(reply_only)).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap(), None);
        assert!(messages::list(&conn, &project_id, None, 30).unwrap().iter().any(|m| m.content == "全部交付验收通过"));
    }

    #[test]
    fn protocol_remedy_does_not_leak_across_phases() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("triage 漏写指令块")).unwrap();
        // 在重发前用户插话，切到 intervention 阶段
        queue_user_text(&conn, &project_id, "改个方向").unwrap();
        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "intervention");
        assert!(!intervention[0].prompt.contains("# 协议纠错"), "旧阶段的协议纠错不得泄漏到干预阶段");
        // 干预阶段首次协议错仍应有一次纠错机会，而不是直接被旧阶段剥夺
        apply_outcome(&conn, &intervention[0].run_id, &ok_text("干预阶段首次忘写指令块")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "running");
    }

    #[test]
    fn failed_stashed_replay_preserves_stash_and_does_not_mark_run_ok() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        // 用户插话，导致组长包含 assign 的合法输出被暂存
        queue_user_text(&conn, &project_id, "等等，先确认一下").unwrap();
        let assign = fence("准备派工。", r#"{"action":"assign","decision":"派给前端","tasks":[{"to":"前端","title":"写页面","detail":"写页面"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        // 模拟在干预前成员被删除，导致重放暂存 assign 时成员无效失败
        conn.execute("DELETE FROM agents WHERE id = ?1", [&agents[1].id]).unwrap();
        let intervention = advance(&conn, &project_id).unwrap();
        let cont = fence("继续原计划。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#);
        assert!(apply_outcome(&conn, &intervention[0].run_id, &ok_text(&cont)).is_err());
        // 事务已整体回滚：run 仍为 running，暂存文本未被销毁
        assert_eq!(crate::store::runs::get(&conn, &intervention[0].run_id).unwrap().status, "running");
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert!(load_snapshot(&inst.context_snapshot_json).unwrap().stashed_text.is_some());
    }

    #[test]
    fn verifier_bounces_missing_deliverable_without_leader_turn_and_stops_at_rework_limit() {
        use crate::orchestrator::verifier::{DeliverableVerifier, TaskVerifier};
        let (conn, project_id, agents) = setup(&["调研"]);
        let folder = std::path::PathBuf::from(projects::get(&conn, &project_id).unwrap().folder_path);
        std::fs::create_dir_all(&folder).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"产出文档","tasks":[{"to":"调研","title":"写分析","detail":"输出 out.md","deliverables":{"files":["out.md"],"requiredHeadings":["结论"]}}]}"#,
        );
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec1 = advance(&conn, &project_id).unwrap();
        assert!(exec1[0].prompt.contains("# 交付契约"));
        let task_id = exec1[0].task_id.clone().unwrap();

        // 第 1 次：成员声称完成但磁盘未创建 out.md -> 客观门禁直接退回成员自修，不进 Review
        let v1 = DeliverableVerifier::default().verify(&folder, &instructions::get_task(&conn, &task_id).unwrap()).unwrap();
        apply_outcome_with_verification(&conn, &exec1[0].run_id, &ok_text("已写完 out.md"), v1).unwrap();
        let after1 = instructions::get_task(&conn, &task_id).unwrap();
        assert_eq!(after1.status, "pending");
        assert_eq!(after1.rework_count, 1);
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "execute");

        // 第 2 次调度仍然是原执行成员，且提示词带入客观缺口
        let exec2 = advance(&conn, &project_id).unwrap();
        assert_eq!(exec2[0].agent_id, agents[1].id);
        assert!(exec2[0].prompt.contains("# 产物核验未通过"));
        assert!(exec2[0].prompt.contains("out.md"));

        // 补齐文件与必备章节后复检通过 -> 进入 Review
        std::fs::write(folder.join("out.md"), "# 分析\n\n## 结论\n通过。").unwrap();
        let v2 = DeliverableVerifier::default().verify(&folder, &instructions::get_task(&conn, &task_id).unwrap()).unwrap();
        apply_outcome_with_verification(&conn, &exec2[0].run_id, &ok_text("已补齐"), v2).unwrap();
        let after2 = instructions::get_task(&conn, &task_id).unwrap();
        assert_eq!(after2.status, "done");
        assert!(after2.verification.as_ref().unwrap().passed);
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "review");

        // 另测达到返工上限后不再无限打回，改为 failed 并移交 Review
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn verifier_hands_over_to_review_when_rework_limit_is_exhausted() {
        use crate::store::instructions::{TaskVerification, VerificationCheck};
        let (conn, project_id, _) = setup(&["调研"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"产出文档","tasks":[{"to":"调研","title":"写分析","detail":"输出 out.md","deliverables":{"files":["out.md"]}}]}"#,
        );
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        let task_id = exec[0].task_id.clone().unwrap();
        // 预设已达默认返工上限 2 次
        conn.execute("UPDATE tasks SET rework_count = 2 WHERE id = ?1", [&task_id]).unwrap();
        let failed_v = TaskVerification {
            passed: false,
            checked_at: 1,
            checks: vec![VerificationCheck { kind: "file".into(), target: "out.md".into(), passed: false, detail: "文件不存在".into() }],
            summary: "0/1 项通过，1 项未通过：out.md（文件不存在）".into(),
        };
        apply_outcome_with_verification(&conn, &exec[0].run_id, &ok_text("还是没写"), Some(failed_v)).unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "failed");
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "review");
    }

    #[test]
    fn review_parallel_peer_review_returns_to_review_and_legacy_snapshot_defaults_to_decide() {
        let (conn, project_id, _) = setup(&["撰写", "审校甲", "审校乙"]);
        start_team(&conn, &project_id);
        let triage = advance(&conn, &project_id).unwrap();
        assert!(triage[0].prompt.contains("单人快通道"));
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"先出初稿","tasks":[{"to":"撰写","title":"写文章","detail":"产出文章"}]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &exec[0].run_id, &ok_text("初稿完成")).unwrap();

        // 组长进入 Review 后发起 2 人并行只读交叉审校
        let review1 = advance(&conn, &project_id).unwrap();
        assert!(review1[0].prompt.contains("只读并行交叉审校"));
        let peer_req = fence(
            "请两位只读复核。",
            r#"{"action":"discuss","to":["审校甲","审校乙"],"topic":"复核文章逻辑与事实"}"#,
        );
        apply_outcome(&conn, &review1[0].run_id, &ok_text(&peer_req)).unwrap();

        let reviewers = advance(&conn, &project_id).unwrap();
        assert_eq!(reviewers.len(), 2);
        assert!(reviewers[0].prompt.contains("# 只读交叉审校"));
        assert!(reviewers[0].prompt.contains("严禁修改任何文件"));
        apply_outcome(&conn, &reviewers[0].run_id, &ok_text("逻辑清晰，同意放行")).unwrap();
        apply_outcome(&conn, &reviewers[1].run_id, &ok_text("事实核对无误")).unwrap();

        // 并行审校全部完成后应回到 review（而非 decide），组长可执行 reply 签收
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "review");
        let review2 = advance(&conn, &project_id).unwrap();
        let signoff = fence("全部审校通过，正式交付。", r#"{"action":"reply","message":"全部审校通过，正式交付。"}"#);
        apply_outcome(&conn, &review2[0].run_id, &ok_text(&signoff)).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap(), None);

        // 旧快照没有 return_phase 字段时默认反序列化为 "decide"
        let legacy = load_snapshot(&Some(r#"{"pending":{"kind":"discuss","agent_ids":["a"],"topic":"t","launched":true}}"#.to_string())).unwrap();
        match legacy.pending {
            Some(state::StoredPending::Discuss { return_phase, .. }) => assert_eq!(return_phase, "decide"),
            _ => panic!("expected legacy discuss pending"),
        }
    }

    #[test]
    fn disjoint_file_tasks_for_different_members_execute_in_parallel_with_isolated_verifier_feedback() {
        let (conn, project_id, _) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let triage = advance(&conn, &project_id).unwrap();
        assert!(triage[0].lightweight_stage);
        assert_eq!(triage[0].stage_label, "组长研判");

        let assign = fence(
            "并行派工。",
            r###"{"action":"assign","decision":"双线并行","tasks":[
                {"to":"前端","title":"写前端文档","detail":"写 docs/fe.md","deliverables":{"files":["docs/fe.md"],"requiredHeadings":["## 概览"]}},
                {"to":"后端","title":"写后端文档","detail":"写 docs/be.md","deliverables":{"files":["docs/be.md"],"requiredHeadings":["## 接口"]}}
            ]}"###,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();

        let wave1 = advance(&conn, &project_id).unwrap();
        assert_eq!(wave1.len(), 2, "互不重叠文件且不同成员的两个任务应并行派发");
        assert!(!wave1[0].lightweight_stage && !wave1[1].lightweight_stage);
        assert!(wave1[0].stage_label.starts_with("执行："));

        // 两个并行任务同时客观核验失败：各自保留独立缺口反馈，且等两个都结束才留在 execute
        let fail_fe = crate::store::instructions::TaskVerification {
            passed: false,
            checked_at: 1,
            checks: vec![crate::store::instructions::VerificationCheck {
                kind: "heading".into(),
                target: "## 概览".into(),
                passed: false,
                detail: "前端文档缺概览".into(),
            }],
            summary: "前端缺口".into(),
        };
        let fail_be = crate::store::instructions::TaskVerification {
            passed: false,
            checked_at: 1,
            checks: vec![crate::store::instructions::VerificationCheck {
                kind: "heading".into(),
                target: "## 接口".into(),
                passed: false,
                detail: "后端文档缺接口".into(),
            }],
            summary: "后端缺口".into(),
        };
        apply_outcome_with_verification(&conn, &wave1[0].run_id, &ok_text("前端提交"), Some(fail_fe)).unwrap();
        // 第二个还在运行，不能提前切 phase
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "execute");
        apply_outcome_with_verification(&conn, &wave1[1].run_id, &ok_text("后端提交"), Some(fail_be)).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "execute");

        // 下一波仍并行自修，各自提示词只带自己的缺口反馈
        let wave2 = advance(&conn, &project_id).unwrap();
        assert_eq!(wave2.len(), 2);
        assert!(wave2[0].prompt.contains("前端文档缺概览") && !wave2[0].prompt.contains("后端文档缺接口"));
        assert!(wave2[1].prompt.contains("后端文档缺接口") && !wave2[1].prompt.contains("前端文档缺概览"));

        // 两个都通过后，第二个结束时统一进入 review
        let pass = crate::store::instructions::TaskVerification {
            passed: true,
            checked_at: 2,
            checks: vec![],
            summary: "通过".into(),
        };
        apply_outcome_with_verification(&conn, &wave2[0].run_id, &ok_text("前端补齐"), Some(pass.clone())).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "execute");
        apply_outcome_with_verification(&conn, &wave2[1].run_id, &ok_text("后端补齐"), Some(pass)).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "review");
    }

    #[test]
    fn overlapping_files_or_same_member_or_check_command_stay_serial() {
        let (conn, project_id, _) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"含重叠文件与命令","tasks":[
                {"to":"前端","title":"任务一","detail":"写 shared.md","deliverables":{"files":["docs/shared.md"]}},
                {"to":"后端","title":"任务二","detail":"也写 shared.md","deliverables":{"files":["docs/shared.md"]}},
                {"to":"后端","title":"任务三","detail":"带核验命令","deliverables":{"files":["docs/other.md"],"checkCommand":"npm test"}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let wave = advance(&conn, &project_id).unwrap();
        assert_eq!(wave.len(), 1, "文件重叠与携带 checkCommand 的任务必须串行执行");
    }

    #[test]
    fn batch_rework_dispatches_disjoint_tasks_in_parallel_with_isolated_feedback() {
        let (conn, project_id, _) = setup(&["定价", "文案"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "双线派工。",
            r#"{"action":"assign","decision":"并行出稿","tasks":[
                {"to":"定价","title":"定价表","detail":"写 docs/pricing.md","deliverables":{"files":["docs/pricing.md"]}},
                {"to":"文案","title":"商品文案","detail":"写 docs/copy.md","deliverables":{"files":["docs/copy.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let wave1 = advance(&conn, &project_id).unwrap();
        assert_eq!(wave1.len(), 2);
        apply_outcome(&conn, &wave1[0].run_id, &ok_text("定价初稿")).unwrap();
        apply_outcome(&conn, &wave1[1].run_id, &ok_text("文案初稿")).unwrap();

        let tasks = instructions::list_tasks(&conn, &inst.id).unwrap();
        assert_eq!(tasks.len(), 2);
        let review = advance(&conn, &project_id).unwrap();
        let batch_rework = fence(
            "两份交付均需修订，同时退回。",
            &format!(
                r#"{{"action":"rework","tasks":[{{"task_id":"{}","feedback":"修正毛利率尾数"}},{{"task_id":"{}","feedback":"删除无依据发货承诺"}}]}}"#,
                tasks[0].id, tasks[1].id
            ),
        );
        apply_outcome(&conn, &review[0].run_id, &ok_text(&batch_rework)).unwrap();

        let wave2 = advance(&conn, &project_id).unwrap();
        assert_eq!(wave2.len(), 2, "批量返工两个互不重叠任务应并行重跑");
        assert!(wave2[0].prompt.contains("修正毛利率尾数") && !wave2[0].prompt.contains("删除无依据发货承诺"));
        assert!(wave2[1].prompt.contains("删除无依据发货承诺") && !wave2[1].prompt.contains("修正毛利率尾数"));
    }

    #[test]
    fn intervention_clears_wait_reason_after_replace_and_completion() {
        let (conn, project_id, _) = setup(&["研究员"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "先写初稿。",
            r#"{"action":"assign","decision":"先出初稿","tasks":[{"to":"研究员","title":"写快报","detail":"写 docs/brief.md"}]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();

        // 执行中途追加补充需求
        queue_user_text(&conn, &project_id, "临时补充：增加汇率敏感性章节").unwrap();
        apply_outcome(&conn, &exec[0].run_id, &ok_text("初稿完成")).unwrap();

        // 切入 intervention 后 wait_reason 携带补充正文
        let interv = advance(&conn, &project_id).unwrap();
        assert_eq!(
            instructions::get(&conn, &inst.id).unwrap().wait_reason.as_deref(),
            Some("临时补充：增加汇率敏感性章节")
        );

        // 组长响应补充并替换派工后，wait_reason 必须立刻清零
        let replace = fence(
            "补充派工。",
            r#"{"action":"assign","disposition":"replace","decision":"补充汇率章节","tasks":[{"to":"研究员","title":"补汇率章节","detail":"补齐章节"}]}"#,
        );
        apply_outcome(&conn, &interv[0].run_id, &ok_text(&replace)).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().wait_reason, None);

        // 最终签收完成后 wait_reason 仍为 None
        let exec2 = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &exec2[0].run_id, &ok_text("已补齐")).unwrap();
        let review = advance(&conn, &project_id).unwrap();
        let done = fence("签收通过。", r#"{"action":"reply","message":"签收通过。"}"#);
        apply_outcome(&conn, &review[0].run_id, &ok_text(&done)).unwrap();
        let completed = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.wait_reason, None);
    }

    #[test]
    fn parallel_wave_blocked_task_waits_for_running_sibling_before_waiting_user() {
        let (conn, project_id, _) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "并行派工。",
            r#"{"action":"assign","decision":"双线并行","tasks":[
                {"to":"前端","title":"写前端","detail":"写 docs/fe.md","deliverables":{"files":["docs/fe.md"]}},
                {"to":"后端","title":"写后端","detail":"写 docs/be.md","deliverables":{"files":["docs/be.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let wave = advance(&conn, &project_id).unwrap();
        assert_eq!(wave.len(), 2);

        // 第一个任务在无预授权下受阻：第二个仍在运行，指令不能提前切 waiting_user
        apply_outcome(&conn, &wave[0].run_id, &denied_text("写前端被拒", "Permission denied on fe")).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().status, "running");
        assert_eq!(instructions::get_task(&conn, wave[0].task_id.as_deref().unwrap()).unwrap().status, "blocked");

        // 第二个并行任务正常完成落库不应报「指令已暂停或结束」；波次归零后统一转 waiting_user
        apply_outcome(&conn, &wave[1].run_id, &ok_text("后端完成")).unwrap();
        assert_eq!(instructions::get_task(&conn, wave[1].task_id.as_deref().unwrap()).unwrap().status, "done");
        let waiting = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert!(waiting.wait_reason.as_deref().unwrap_or("").contains("Permission denied on fe"));
    }

    #[test]
    fn pause_for_cleanup_marks_sibling_running_tasks_failed() {
        let (conn, project_id, _) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "并行派工。",
            r#"{"action":"assign","decision":"双线并行","tasks":[
                {"to":"前端","title":"写前端","detail":"写 docs/fe.md","deliverables":{"files":["docs/fe.md"]}},
                {"to":"后端","title":"写后端","detail":"写 docs/be.md","deliverables":{"files":["docs/be.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let wave = advance(&conn, &project_id).unwrap();
        assert_eq!(wave.len(), 2);

        let mut dirty = failed_text("异常中止");
        dirty.cleanup_complete = false;
        apply_outcome(&conn, &wave[0].run_id, &dirty).unwrap();

        let tasks = instructions::list_tasks(&conn, &inst.id).unwrap();
        assert!(tasks.iter().all(|t| t.status == "failed" && t.finished_at.is_some()), "同波次并行任务不应滞留 running：{tasks:?}");
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().status, "waiting_user");
        assert_eq!(crate::store::runs::get(&conn, &wave[1].run_id).unwrap().status, "cancelled");
    }

    #[test]
    fn parallel_wave_simultaneous_auto_elevations_and_requeued_protection_work_cleanly() {
        let (conn, project_id, _) = setup(&["前端", "后端", "文档"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "三任务派工。",
            r#"{"action":"assign","decision":"并行两路加一路串行","tasks":[
                {"to":"前端","title":"前端任务","detail":"写 docs/fe.md","deliverables":{"files":["docs/fe.md"]}},
                {"to":"后端","title":"后端任务","detail":"写 docs/be.md","deliverables":{"files":["docs/be.md"]}},
                {"to":"前端","title":"后续任务","detail":"写 docs/next.md","deliverables":{"files":["docs/next.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let wave1 = advance(&conn, &project_id).unwrap();
        assert_eq!(wave1.len(), 2);

        // 两个并行任务同时命中适配器权限拒绝 -> 两条提权记录互不覆盖
        apply_outcome(&conn, &wave1[0].run_id, &denied_text("前端被拒", "denied-fe")).unwrap();
        apply_outcome(&conn, &wave1[1].run_id, &denied_text("后端被拒", "denied-be")).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "execute");

        // 提权任务串行重跑，第一条带 denied-fe，第二条带 denied-be
        let retry1 = advance(&conn, &project_id).unwrap();
        assert_eq!(retry1.len(), 1);
        assert!(retry1[0].elevated && retry1[0].prompt.contains("denied-fe"));
        apply_outcome(&conn, &retry1[0].run_id, &ok_text("前端提权完成")).unwrap();

        let retry2 = advance(&conn, &project_id).unwrap();
        assert_eq!(retry2.len(), 1);
        assert!(retry2[0].elevated && retry2[0].prompt.contains("denied-be"));
        apply_outcome(&conn, &retry2[0].run_id, &ok_text("后端提权完成")).unwrap();

        // 场景二：核验打回与同波次失败并存：被核验重新入队的任务不应被同波次失败任务误标 cancelled，未开始的后续任务应被 cancelled
        let (conn2, project2, _) = setup(&["前端", "后端"]);
        start_team(&conn2, &project2);
        let inst2 = instructions::active_instruction(&conn2, &project2).unwrap().unwrap();
        let triage2 = advance(&conn2, &project2).unwrap();
        let assign2 = fence(
            "派工。",
            r#"{"action":"assign","decision":"并行两路加未开始第三路","tasks":[
                {"to":"前端","title":"任务一","detail":"写 docs/a.md","deliverables":{"files":["docs/a.md"]}},
                {"to":"后端","title":"任务二","detail":"写 docs/b.md","deliverables":{"files":["docs/b.md"]}},
                {"to":"前端","title":"任务三","detail":"写 docs/c.md","deliverables":{"files":["docs/c.md"]}}
            ]}"#,
        );
        apply_outcome(&conn2, &triage2[0].run_id, &ok_text(&assign2)).unwrap();
        let w = advance(&conn2, &project2).unwrap();
        assert_eq!(w.len(), 2);
        let fail_v = crate::store::instructions::TaskVerification {
            passed: false,
            checked_at: 1,
            checks: vec![crate::store::instructions::VerificationCheck {
                kind: "file".into(),
                target: "docs/a.md".into(),
                passed: false,
                detail: "文件缺失".into(),
            }],
            summary: "缺少 docs/a.md".into(),
        };
        // 任务一先核验打回（重新入队 pending），随后任务二执行失败
        apply_outcome_with_verification(&conn2, &w[0].run_id, &ok_text("提交一"), Some(fail_v)).unwrap();
        apply_outcome(&conn2, &w[1].run_id, &failed_text("执行二崩溃")).unwrap();
        let all = instructions::list_tasks(&conn2, &inst2.id).unwrap();
        assert_eq!(all[0].status, "pending", "波次内被核验打回的任务一不应被误标为 cancelled");
        assert_eq!(all[1].status, "failed");
        assert_eq!(all[2].status, "cancelled", "尚未开始的后续任务三应被取消");
        assert_eq!(instructions::get(&conn2, &inst2.id).unwrap().phase, "review");

        // 场景三：波次内任务二先失败，随后任务一触发自动提权 -> 波次归零时仍应识别 wave_failed 切入 review
        let (conn3, project3, _) = setup(&["前端", "后端"]);
        projects::set_elevation_allowed(&conn3, &project3, true).unwrap();
        start_team(&conn3, &project3);
        let inst3 = instructions::active_instruction(&conn3, &project3).unwrap().unwrap();
        let triage3 = advance(&conn3, &project3).unwrap();
        let assign3 = fence(
            "派工。",
            r#"{"action":"assign","decision":"并行两路","tasks":[
                {"to":"前端","title":"任务一","detail":"写 docs/a.md","deliverables":{"files":["docs/a.md"]}},
                {"to":"后端","title":"任务二","detail":"写 docs/b.md","deliverables":{"files":["docs/b.md"]}}
            ]}"#,
        );
        apply_outcome(&conn3, &triage3[0].run_id, &ok_text(&assign3)).unwrap();
        let w3 = advance(&conn3, &project3).unwrap();
        assert_eq!(w3.len(), 2);
        apply_outcome(&conn3, &w3[1].run_id, &failed_text("后端失败")).unwrap();
        apply_outcome(&conn3, &w3[0].run_id, &denied_text("前端被拒", "denied-a")).unwrap();
        assert_eq!(instructions::get(&conn3, &inst3.id).unwrap().phase, "review");
    }

    #[test]
    fn historical_failed_task_does_not_hijack_serial_rework_or_verifier_bounce() {
        let (conn, project_id, _) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        // 三个任务串行（共享同一交付文件），前两个成功、第三个失败
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"三步串行","tasks":[
                {"to":"前端","title":"任务一","detail":"改 docs/shared.md","deliverables":{"files":["docs/shared.md"]}},
                {"to":"后端","title":"任务二","detail":"改 docs/shared.md","deliverables":{"files":["docs/shared.md"]}},
                {"to":"前端","title":"任务三","detail":"改 docs/shared.md","deliverables":{"files":["docs/shared.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let t1 = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &t1[0].run_id, &ok_text("一完成")).unwrap();
        let t2 = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &t2[0].run_id, &ok_text("二完成")).unwrap();
        let t3 = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &t3[0].run_id, &failed_text("三失败")).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "review");

        let tasks = instructions::list_tasks(&conn, &inst.id).unwrap();
        assert_eq!(tasks[2].status, "failed");
        // 组长选择只返工任务一与任务二（任务三保持历史 failed）
        let review = advance(&conn, &project_id).unwrap();
        let rework = fence(
            "返工前两步。",
            &format!(
                r#"{{"action":"rework","tasks":[{{"task_id":"{}","feedback":"修任务一"}},{{"task_id":"{}","feedback":"修任务二"}}]}}"#,
                tasks[0].id, tasks[1].id
            ),
        );
        apply_outcome(&conn, &review[0].run_id, &ok_text(&rework)).unwrap();

        // 任务一执行并被核验打回 -> 必须留在 execute（不被历史失败任务三劫持到 review）
        let r1 = advance(&conn, &project_id).unwrap();
        assert_eq!(r1.len(), 1);
        let gap = crate::store::instructions::TaskVerification {
            passed: false,
            checked_at: 2,
            checks: vec![crate::store::instructions::VerificationCheck {
                kind: "heading".into(),
                target: "## 摘要".into(),
                passed: false,
                detail: "缺摘要".into(),
            }],
            summary: "缺摘要".into(),
        };
        apply_outcome_with_verification(&conn, &r1[0].run_id, &ok_text("第一次返工"), Some(gap)).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "execute");

        // 任务一补齐通过 -> 必须留在 execute 继续串行执行任务二
        let r1_retry = advance(&conn, &project_id).unwrap();
        let pass = crate::store::instructions::TaskVerification { passed: true, checked_at: 3, checks: vec![], summary: "通过".into() };
        apply_outcome_with_verification(&conn, &r1_retry[0].run_id, &ok_text("补齐通过"), Some(pass.clone())).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "execute");

        // 任务二完成 -> 全部 pending 清零后进入 review
        let r2 = advance(&conn, &project_id).unwrap();
        assert_eq!(r2[0].task_id.as_deref(), Some(tasks[1].id.as_str()));
        apply_outcome_with_verification(&conn, &r2[0].run_id, &ok_text("二返工通过"), Some(pass)).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "review");
    }

    #[test]
    fn rebuild_turn_at_turn_limit_does_not_mutate_instruction_status() {
        let (conn, project_id, agents) = setup(&["前端", "后端"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "并行派工。",
            r#"{"action":"assign","decision":"双线并行","tasks":[
                {"to":"前端","title":"写前端","detail":"写 docs/fe.md","deliverables":{"files":["docs/fe.md"]}},
                {"to":"后端","title":"写后端","detail":"写 docs/be.md","deliverables":{"files":["docs/be.md"]}}
            ]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("fe-sess")).unwrap();
        let wave = advance(&conn, &project_id).unwrap();
        assert_eq!(wave.len(), 2);

        // 把 turn_count 顶到上限
        let limit = i64::from(state::instruction_limits(&instructions::get(&conn, &inst.id).unwrap()).unwrap().turns_per_instruction);
        conn.execute("UPDATE instructions SET turn_count = ?1 WHERE id = ?2", rusqlite::params![limit, inst.id]).unwrap();

        // 回合上限处 rebuild_turn 返回 None 且绝不能把指令改成 waiting_user
        assert!(rebuild_turn(&conn, &wave[0].run_id, &dead_session("fe-sess")).unwrap().is_none());
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().status, "running");

        // 原失败与并行兄弟的成功结果都能正常落库
        apply_outcome(&conn, &wave[0].run_id, &dead_session("fe-sess")).unwrap();
        apply_outcome(&conn, &wave[1].run_id, &ok_text("后端完成")).unwrap();
        assert_eq!(instructions::get_task(&conn, wave[1].task_id.as_deref().unwrap()).unwrap().status, "done");
    }

    #[test]
    fn rebuild_turn_preserves_deliverables_rework_feedback_and_real_denial_reason() {
        let (conn, project_id, agents) = setup(&["前端"]);
        conn.execute("UPDATE agents SET cli = 'codex', session_id = 'codex-s1' WHERE id = ?1", [&agents[1].id]).unwrap();
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "派工。",
            r###"{"action":"assign","decision":"写文档","tasks":[{"to":"前端","title":"写文档","detail":"写 docs/spec.md","deliverables":{"files":["docs/spec.md"],"requiredHeadings":["## 结论"]}}]}"###,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();

        // 首次执行命中核验打回（写入 VERIFY_GAP_MARKER 反馈）
        let turn1 = advance(&conn, &project_id).unwrap();
        let gap = crate::store::instructions::TaskVerification {
            passed: false,
            checked_at: 1,
            checks: vec![crate::store::instructions::VerificationCheck {
                kind: "heading".into(),
                target: "## 结论".into(),
                passed: false,
                detail: "缺少结论章节".into(),
            }],
            summary: "缺结论".into(),
        };
        apply_outcome_with_verification(&conn, &turn1[0].run_id, &ok_text("初稿"), Some(gap)).unwrap();

        // 核验自修回合启动后遇死会话重建 -> 必须保留交付契约与产物核验缺口
        agents::set_session(&conn, &agents[1].id, Some("codex-s1")).unwrap();
        let turn2 = advance(&conn, &project_id).unwrap();
        let rebuilt_rework = rebuild_turn(&conn, &turn2[0].run_id, &dead_session("codex-s1")).unwrap().expect("应重建返工回合");
        assert!(rebuilt_rework.prompt.contains("# 交付契约"), "重建后应保留交付契约");
        assert!(rebuilt_rework.prompt.contains("缺少结论章节"), "重建后应保留产物核验缺口反馈");

        // 接着模拟权限拒绝触发自动提权，然后提权回合遇死会话重建 -> 提权原因必须是真实被拒原因而非 SESSION_REMEDY
        apply_outcome(&conn, &rebuilt_rework.run_id, &denied_text("写入被拒", "EACCES /etc/lock")).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("codex-s2")).unwrap();
        let elev_turn = advance(&conn, &project_id).unwrap();
        assert!(elev_turn[0].elevated);
        let rebuilt_elev = rebuild_turn(&conn, &elev_turn[0].run_id, &dead_session("codex-s2")).unwrap().expect("应重建提权回合");
        assert!(rebuilt_elev.prompt.contains("# 交付契约"));
        assert!(rebuilt_elev.prompt.contains("EACCES /etc/lock"), "应保留真实被拒原因，实际：{}", rebuilt_elev.prompt);
        assert!(!rebuilt_elev.prompt.contains("自动补救：会话不可用"), "不得把 SESSION_REMEDY 当成权限被拒原因");
    }

    #[test]
    fn intervention_note_survives_failed_turn_and_retry_and_direct_clears_wait_reason() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let triage = advance(&conn, &project_id).unwrap();
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"写文档","tasks":[{"to":"前端","title":"写文档","detail":"写 docs/a.md"}]}"#,
        );
        apply_outcome(&conn, &triage[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();

        // 排队一条补充，再排队一条点名
        queue_user_text(&conn, &project_id, "必须保留脱敏附录").unwrap();
        let mention_msg = messages::insert(&conn, &project_id, "user", None, "instruction", "@前端 检查附录").unwrap();
        instructions::enqueue_input(&conn, &inst.id, mention_msg.id, "direct", Some(&agents[1].id)).unwrap();
        apply_outcome(&conn, &exec[0].run_id, &ok_text("完成初稿")).unwrap();

        // 第一次进入 intervention，组长回合失败 -> wait_reason 被失败原因覆盖
        let interv1 = advance(&conn, &project_id).unwrap();
        assert!(interv1[0].prompt.contains("必须保留脱敏附录"));
        let mut failed_interv = failed_text("");
        failed_interv.error = Some("临时上游失败".into());
        apply_outcome(&conn, &interv1[0].run_id, &failed_interv).unwrap();
        let waiting = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.wait_reason.as_deref(), Some("临时上游失败"));

        // 用户点击重试（wait_reason 清为 None），再次调度 intervention 仍须完整带入原补充正文
        resume_instruction(&conn, &inst.id, "retry", None).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().wait_reason, None);
        let interv2 = advance(&conn, &project_id).unwrap();
        assert!(interv2[0].prompt.contains("必须保留脱敏附录"), "重试 intervention 后不应丢失原补充内容");

        // 组长回复 continue -> 消费下一条排队的 direct 点名时必须清零 wait_reason
        let cont = fence("收到，继续。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#);
        apply_outcome(&conn, &interv2[0].run_id, &ok_text(&cont)).unwrap();
        let direct_inst = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(direct_inst.phase, "direct");
        assert_eq!(direct_inst.wait_reason, None);
    }

    #[test]
    fn preauthorized_member_reuses_elevation_for_rework_and_later_tasks_within_same_instruction() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        let assign = fence(
            "拆两步执行。",
            r#"{"action":"assign","decision":"拆两步","tasks":[{"to":"前端","title":"任务一","detail":"做第一步"},{"to":"前端","title":"任务二","detail":"做第二步"}]}"#,
        );
        apply_outcome(&conn, &leader.run_id, &ok_text(&assign)).unwrap();

        // 任务一首次普通权限执行被拒 -> 自动提权重跑
        let t1 = advance(&conn, &project_id).unwrap().remove(0);
        assert!(!t1.elevated);
        apply_outcome(&conn, &t1.run_id, &denied_text("权限受阻", "run_terminal_command（需要审批）")).unwrap();
        let t1_retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(t1_retry.elevated);
        apply_outcome(&conn, &t1_retry.run_id, &ok_text("任务一完成")).unwrap();

        // 同指令内同一成员的任务二直接沿用最高权限，不再白撞一次墙
        let t2 = advance(&conn, &project_id).unwrap().remove(0);
        assert!(t2.elevated, "开启自动提权时，同指令后续任务应直接沿用该成员已触发的提权");
        apply_outcome(&conn, &t2.run_id, &ok_text("任务二完成")).unwrap();

        // 组长在验收阶段先发起一轮只读复核讨论（验证 discuss 不会冲掉 elevated_agents），再打回任务一返工
        let inst_id = instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id;
        let task1_id = instructions::list_tasks(&conn, &inst_id).unwrap()[0].id.clone();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        let discuss = fence("请复核。", r#"{"action":"discuss","to":["前端"],"topic":"复核口径"}"#);
        apply_outcome(&conn, &review.run_id, &ok_text(&discuss)).unwrap();
        let reviewer = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &reviewer.run_id, &ok_text("建议修改两处口径表述")).unwrap();

        let review_after_discuss = advance(&conn, &project_id).unwrap().remove(0);
        let rework = fence(
            "修改两处口径。",
            &format!(r#"{{"action":"rework","tasks":[{{"taskId":"{task1_id}","feedback":"改两处口径"}}]}}"#),
        );
        apply_outcome(&conn, &review_after_discuss.run_id, &ok_text(&rework)).unwrap();
        let t1_rework = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(t1_rework.task_id.as_deref(), Some(task1_id.as_str()));
        assert!(t1_rework.elevated, "经过审校讨论后的返工回合仍应直接沿用最高权限");
        apply_outcome(&conn, &t1_rework.run_id, &ok_text("返工完成")).unwrap();

        // 组长签收完成本条指令
        let review2 = advance(&conn, &project_id).unwrap().remove(0);
        let done = fence("全部验收通过。", r#"{"action":"reply","message":"交付完成"}"#);
        apply_outcome(&conn, &review2.run_id, &ok_text(&done)).unwrap();

        // 下一条新指令应自动恢复该成员的原权限档位
        start_team(&conn, &project_id);
        let next_exec = assign_one(&conn, &project_id);
        assert!(!next_exec.elevated, "新指令必须恢复成员原权限档位");
    }

    #[test]
    fn fresh_turn_injects_rules_once_and_resumed_turn_skips_unchanged_rules_until_modified() {
        let dir = tempfile::tempdir().unwrap();
        crate::rules::save(
            dir.path(),
            "财务规范.md",
            "# 财务规范\n\n红线：严禁使用浮点数存储金额_v1\n",
        )
        .unwrap();
        let conn = open_in_memory().unwrap();
        let folder = dir.path().to_string_lossy().into_owned();
        let project = projects::create(&conn, "账本", "计费重构", &folder).unwrap();
        let _leader = agents::create(&conn, &project.id, &NewAgent {
            name: "组长".into(),
            role: "管理".into(),
            persona: PERSONA.into(),
            cli: "claude".into(),
            model: None,
            is_leader: true,
            reasoning_effort: None,
            execution_permission: None,
        }).unwrap();
        let _dev = agents::create(&conn, &project.id, &NewAgent {
            name: "后端".into(),
            role: "开发".into(),
            persona: PERSONA.into(),
            cli: "codex".into(),
            model: None,
            is_leader: false,
            reasoning_effort: None,
            execution_permission: None,
        }).unwrap();

        start_team(&conn, &project.id);
        // 首回合（新会话）：规章正文与核心回合约束只应注入一次，不得双重拼接
        let triage = advance(&conn, &project.id).unwrap().remove(0);
        assert_eq!(
            triage.prompt.matches("红线：严禁使用浮点数存储金额_v1").count(),
            1,
            "新会话首回合不应把同一份规章全文注入两遍"
        );
        assert_eq!(
            triage.prompt.matches("本次调用只是你的一次发言").count(),
            1,
            "新会话首回合不应把回合约束注入两遍"
        );
        assert_eq!(
            triage.prompt.matches("- 后端｜开发").count(),
            1,
            "新会话首回合不应把花名册注入两遍"
        );
        let mut discuss_ok = ok_text(&fence("先讨论。", r#"{"action":"discuss","to":["后端"],"topic":"精度方案"}"#));
        discuss_ok.session_id = Some("leader-session".into());
        apply_outcome(&conn, &triage.run_id, &discuss_ok).unwrap();

        let member_discuss = advance(&conn, &project.id).unwrap().remove(0);
        assert_eq!(
            member_discuss.prompt.matches("红线：严禁使用浮点数存储金额_v1").count(),
            1
        );
        let mut member_ok = ok_text("同意用 i64 微美分");
        member_ok.session_id = Some("dev-session".into());
        apply_outcome(&conn, &member_discuss.run_id, &member_ok).unwrap();

        // 组长第二回合（续接同一 session，且规章与花名册版本均未变）：只发版本对账与精简协议，不再重塞整套规章与花名册正文
        let decide = advance(&conn, &project.id).unwrap().remove(0);
        assert!(
            !decide.prompt.contains("红线：严禁使用浮点数存储金额_v1"),
            "续接会话且规章未变时不应每回合重复塞入完整规章正文"
        );
        assert!(decide.prompt.contains("与本会话已加载规章一致"));
        assert!(
            !decide.prompt.contains("- 后端｜开发") && decide.prompt.contains("与本会话已加载花名册一致"),
            "续接会话且花名册未变时不应重复展开成员清单：{}",
            decide.prompt
        );
        assert!(
            decide.prompt.contains("同会话精简提醒"),
            "续接正常回合应使用精简协议提醒以降低重复 Token：{}",
            decide.prompt
        );
        let assign = fence(
            "定稿派工。",
            r#"{"action":"assign","decision":"使用 i64","tasks":[{"to":"后端","title":"实现扣费","detail":"写 deduct.rs"}]}"#,
        );
        apply_outcome(&conn, &decide.run_id, &ok_text(&assign)).unwrap();

        // 成员执行回合（续接 dev-session，规章仍未变）：同样不重复展开规章全文
        let exec = advance(&conn, &project.id).unwrap().remove(0);
        assert!(!exec.prompt.contains("红线：严禁使用浮点数存储金额_v1"));
        // 在验收前模拟磁盘规章发生更新（即使未经过应用内通知，版本号也已改变）
        crate::rules::save(
            dir.path(),
            "财务规范.md",
            "# 财务规范\n\n红线：严禁浮点数且必须记录税率精度_v2\n",
        )
        .unwrap();
        let mut exec_ok = ok_text("已完成 deduct.rs");
        exec_ok.session_id = Some("dev-session".into());
        apply_outcome(&conn, &exec.run_id, &exec_ok).unwrap();

        // 组长验收回合（规章版本已变）：必须重新注入新版规章全文
        let review = advance(&conn, &project.id).unwrap().remove(0);
        assert_eq!(
            review.prompt.matches("红线：严禁浮点数且必须记录税率精度_v2").count(),
            1,
            "规章版本变化后，续接会话必须注入最新规章全文"
        );
    }

    #[test]
    fn instruction_pauses_at_reported_cost_limit_and_refuses_retry_supplement_or_elevation() {
        let (conn, project_id, _) = setup(&["开发"]);
        crate::runtime_settings::save(
            &conn,
            &crate::runtime_settings::RuntimeSettings {
                assistant_cli: None,
                limits: crate::runtime_settings::RuntimeLimits {
                    max_cost_cents: Some(50), // $0.50 上限
                    ..crate::runtime_settings::RuntimeLimits::default()
                },
            },
        )
        .unwrap();

        start_team(&conn, &project_id);
        let triage = advance(&conn, &project_id).unwrap().remove(0);
        let assign = fence(
            "派工。",
            r#"{"action":"assign","decision":"拆分两步","tasks":[{"to":"开发","title":"第一步","detail":"实现"},{"to":"开发","title":"第二步","detail":"验证"}]}"#,
        );
        let mut triage_ok = ok_text(&assign);
        triage_ok.usage = Some(crate::adapters::Usage {
            input_tokens: Some(10_000),
            output_tokens: Some(500),
            cost_usd: Some(0.30),
            ..Default::default()
        });
        apply_outcome(&conn, &triage.run_id, &triage_ok).unwrap();

        // 累计 $0.30 < $0.50，第一步正常启动
        let step1 = advance(&conn, &project_id).unwrap().remove(0);
        let mut step1_ok = ok_text("第一步已完成");
        step1_ok.usage = Some(crate::adapters::Usage {
            input_tokens: Some(12_000),
            output_tokens: Some(800),
            cost_usd: Some(0.25),
            ..Default::default()
        });
        apply_outcome(&conn, &step1.run_id, &step1_ok).unwrap();

        // 累计已报告费用 $0.55 >= $0.50：下一步调度立即熔断转为 waiting_user
        assert!(advance(&conn, &project_id).unwrap().is_empty(), "达到费用上限后不应继续派生新回合");
        let paused = instructions::active_instruction(&conn, &project_id).unwrap().expect("指令应处于等待用户状态");
        assert_eq!(paused.status, "waiting_user");
        assert!(paused.wait_reason.as_deref().unwrap_or("").contains("费用"), "{paused:?}");

        // 重试与补充均须明确拒绝，防止死循环
        assert!(super::intervention::resume_instruction(&conn, &paused.id, "retry", None).is_err());
        assert!(super::intervention::resume_instruction(&conn, &paused.id, "supplement", Some("继续跑完")).is_err());
        // 放弃正常放行
        let abandoned = super::intervention::resume_instruction(&conn, &paused.id, "abandon", None).unwrap();
        assert_eq!(abandoned.status, "abandoned");
    }

    #[test]
    fn collab_modes_enforce_independent_blind_isolation_and_graded_review() {
        let (conn, project_id, agents) = setup(&["点子王", "后端大师", "审查官"]);
        agents::set_session(&conn, &agents[1].id, Some("existing-idea-session")).unwrap();
        messages::insert(&conn, &project_id, "agent", Some(&agents[2].id), "discussion", "历史先入为主锚定文本_SECRET_ANCHOR").unwrap();

        begin_user_instruction(&conn, &project_id, "优化实时扣费流水表的动效与接口性能").unwrap();
        let triage = advance(&conn, &project_id).unwrap().remove(0);
        let leader_turn = fence(
            "我初步倾向于直接砍掉过渡动画改纯静态表格_LEADER_DRAFT_SECRET。",
            r#"{"action":"discuss","mode":"independent","to":["点子王","后端大师"],"topic":"围绕实时扣费流水表给出优化方案"}"#,
        );
        apply_outcome(&conn, &triage.run_id, &ok_text(&leader_turn)).unwrap();

        let blind_specs = advance(&conn, &project_id).unwrap();
        assert_eq!(blind_specs.len(), 2);
        for spec in &blind_specs {
            assert!(spec.isolated_session, "independent 模式必须启用会话盲隔离");
            assert!(spec.prompt.contains("独立出方案"), "提示词应标明独立出方案语义：{}", spec.prompt);
            assert!(!spec.prompt.contains("LEADER_DRAFT_SECRET"), "严禁把组长初稿泄漏给独立方案模型：{}", spec.prompt);
            assert!(!spec.prompt.contains("SECRET_ANCHOR"), "严禁把历史他人发言泄漏给独立方案模型：{}", spec.prompt);
        }
        // 群聊应留下可见的组长多角色 @ 调度轨迹
        let chat_list = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(
            chat_list.iter().any(|m| m.content.contains("@点子王") && m.content.contains("@后端大师") && m.content.contains("独立出方案")),
            "群聊应记录组长多角色 @ 轨迹：{chat_list:?}"
        );

        let mut idea_out = ok_text("独立方案甲：用 CSS 硬件加速微动效");
        idea_out.session_id = Some("temp-isolated-session".into());
        apply_outcome(&conn, &blind_specs[0].run_id, &idea_out).unwrap();
        apply_outcome(&conn, &blind_specs[1].run_id, &ok_text("独立方案乙：后端批量聚合游标推送")).unwrap();

        // 盲隔离回合不得污染成员原本的主会话 ID
        let idea_after = agents::get(&conn, &agents[1].id).unwrap();
        assert_eq!(idea_after.session_id.as_deref(), Some("existing-idea-session"));

        // 裁定阶段组长再请审查官以 review 模式做风险分级审查
        let decide = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(
            &conn,
            &decide.run_id,
            &ok_text(&fence(
                "合并两套方案前请审查官把关。",
                r#"{"action":"discuss","mode":"review","to":["审查官"],"topic":"审查动效与游标聚合方案的上线风险"}"#,
            )),
        )
        .unwrap();
        let review_spec = advance(&conn, &project_id).unwrap().remove(0);
        assert!(!review_spec.isolated_session);
        assert!(review_spec.prompt.contains("【阻断问题】") && review_spec.prompt.contains("【改进建议】"), "{}", review_spec.prompt);
    }

    #[test]
    fn multi_mention_choreography_readonly_direct_and_bounded_peer_assist() {
        let (conn, project_id, agents) = setup(&["点子王", "后端大师", "审查官"]);
        // 将审查官配置为只读权限档位（codex -> read-only）
        conn.execute("UPDATE agents SET execution_permission = 'read-only' WHERE id = ?1", [&agents[3].id]).unwrap();

        // 1. 单点 @ 只读角色：ChatService::request 应自动使用 RunMode::Discuss（只读），而非可写 Execute
        let direct_msg = messages::insert(&conn, &project_id, "user", None, "chat", "@审查官 帮我检查一下税率精度规则").unwrap();
        let prepared = crate::chat::ChatService::send(&conn, &project_id, direct_msg.id, false).unwrap();
        let req = crate::chat::ChatService::request(&prepared, std::path::PathBuf::from("/tmp/site"));
        assert_eq!(req.mode, crate::adapters::RunMode::Discuss, "只读角色被点名时必须以只读 Discuss 模式运行");

        // 2. 单条消息内嵌多角色 @ 编排（即使以 @ 开头！）：必须走组长负责制并向组长注入点名顺序约束
        let inst = begin_user_instruction(
            &conn,
            &project_id,
            "@点子王 一起出个动效方案，然后后端交给@后端大师 实现，最后@审查官 审一下",
        )
        .unwrap();
        assert_eq!(inst.kind, "team", "包含多个 @ 角色的编排消息应进入组长负责制");
        let triage = advance(&conn, &project_id).unwrap().remove(0);
        assert!(
            triage.prompt.contains("@点子王") && triage.prompt.contains("@后端大师") && triage.prompt.contains("@审查官"),
            "组长 Triage 提示词应注入用户显式 @ 编排清单：{}",
            triage.prompt
        );

        // 3. 角色互相 @（成员执行完成后发起协助请求 -> 唤醒被 @ 同事只读答复 -> 回流组长 Review，且受 3 跳上限保护）
        apply_outcome(
            &conn,
            &triage.run_id,
            &ok_text(&fence(
                "先派后端实现接口。",
                r#"{"action":"assign","decision":"派发后端接口","tasks":[{"to":"后端大师","title":"实现扣费接口","detail":"编写 deduct.rs"}]}"#,
            )),
        )
        .unwrap();
        let exec_spec = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(
            &conn,
            &exec_spec.run_id,
            &ok_text("接口草稿已完成。\n协助请求：@审查官｜请确认幂等重放返回 200 还是 409 更合规"),
        )
        .unwrap();

        // 应进入同级协助只读回合，且不消耗组长 discuss_rounds
        let after_exec = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(after_exec.phase, "discuss");
        assert_eq!(after_exec.discuss_rounds, 0);
        let peer_specs = advance(&conn, &project_id).unwrap();
        assert_eq!(peer_specs.len(), 1);
        assert_eq!(peer_specs[0].agent_id, agents[3].id);
        assert_eq!(peer_specs[0].mode, "discuss");
        assert!(peer_specs[0].prompt.contains("同事点名协助") && peer_specs[0].prompt.contains("后端大师"), "{}", peer_specs[0].prompt);

        // 审查官在同级协助中连续再 @ 点子王（第 2 跳）-> 点子王再 @ 审查官（第 3 跳）-> 第 4 跳触顶不再派生，直接回流组长 Review
        apply_outcome(
            &conn,
            &peer_specs[0].run_id,
            &ok_text("建议返回 200 附幂等标记。\n协助请求：@点子王｜交互提示文案怎么写更自然"),
        )
        .unwrap();
        let hop2 = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(hop2.agent_id, agents[1].id);
        apply_outcome(
            &conn,
            &hop2.run_id,
            &ok_text("提示『已为您核对上次扣费结果』。\n协助请求：@审查官｜这句文案合规吗"),
        )
        .unwrap();
        let hop3 = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(hop3.agent_id, agents[3].id);
        apply_outcome(
            &conn,
            &hop3.run_id,
            &ok_text("完全合规。\n协助请求：@点子王｜再确认一次字号"),
        )
        .unwrap();

        // 已达 3 跳上限：第 4 次互 @ 自动收敛，回流原执行阶段让后端大师根据同事答复完成最终交付！
        let back_to_caller = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(back_to_caller.phase, "execute");
        let caller_resume = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(caller_resume.agent_id, agents[2].id, "应回流原执行成员后端大师完成收尾");
        assert!(
            caller_resume.prompt.contains("同事协助已回复") && caller_resume.prompt.contains("完全合规"),
            "回流执行提示词应带上同事答复上下文：{}",
            caller_resume.prompt
        );
        apply_outcome(&conn, &caller_resume.run_id, &ok_text("已按审查官意见采用 200 幂等返回并完成 deduct.rs")).unwrap();
        let back_to_leader = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(back_to_leader.phase, "review");
        let tasks = instructions::list_tasks(&conn, &inst.id).unwrap();
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].rework_count, 0, "同级协助回流不应消耗返工配额");
    }

    #[test]
    fn parallel_execute_wave_queues_multiple_peer_assists_without_dropping() {
        let (conn, project_id, agents) = setup(&["点子王", "后端大师", "审查官"]);
        let inst = begin_user_instruction(&conn, &project_id, "并行完成前后端改造").unwrap();
        let triage = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(
            &conn,
            &triage.run_id,
            &ok_text(&fence(
                "前后端互不重叠并行执行。",
                r#"{"action":"assign","decision":"并行派工","tasks":[
                    {"to":"点子王","title":"前端页面","detail":"写 ui.tsx","deliverables":{"files":["src/ui.tsx"]}},
                    {"to":"后端大师","title":"后端接口","detail":"写 api.rs","deliverables":{"files":["src/api.rs"]}}
                ]}"#,
            )),
        )
        .unwrap();

        let wave = advance(&conn, &project_id).unwrap();
        assert_eq!(wave.len(), 2, "互不重叠文件应并行调度 2 个执行任务");
        apply_outcome(&conn, &wave[0].run_id, &ok_text("前端草稿就绪。\n协助请求：@审查官｜按钮禁用态文案是否合规")).unwrap();
        apply_outcome(&conn, &wave[1].run_id, &ok_text("后端草稿就绪。\n协助请求：@审查官｜错误码字段命名是否符合审计规范")).unwrap();

        // 第 1 个协助请求启动
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "discuss");
        let assist1 = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(assist1.agent_id, agents[3].id);
        assert!(assist1.prompt.contains("按钮禁用态文案"));
        apply_outcome(&conn, &assist1.run_id, &ok_text("禁用态文案合规。")).unwrap();

        // 第 2 个并行成员的协助请求未被丢弃，紧接着调度
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "discuss");
        let assist2 = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(assist2.agent_id, agents[3].id);
        assert!(assist2.prompt.contains("错误码字段命名"));
        apply_outcome(&conn, &assist2.run_id, &ok_text("统一用 audit_error_code。")).unwrap();

        // 两个协助请求均完成后回流 execute，两名原成员继续收尾并交付
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "execute");
        let resume_wave = advance(&conn, &project_id).unwrap();
        assert_eq!(resume_wave.len(), 2);
        for spec in resume_wave {
            apply_outcome(&conn, &spec.run_id, &ok_text("已根据审查官回复完成最终实现")).unwrap();
        }
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "review");
    }

    #[test]
    fn leader_ask_options_pause_for_user_choice_unless_goal_mode_auto_resolves() {
        let (conn, project_id, _agents) = setup(&["点子王", "后端大师"]);

        // 1. 默认模式（goal_mode == false）：组长输出 ask 后挂起等待用户选择选项
        let inst1 = begin_user_instruction(&conn, &project_id, "重构计费结算中心").unwrap();
        assert!(!inst1.goal_mode);
        let triage1 = advance(&conn, &project_id).unwrap().remove(0);
        let ask_turn = fence(
            "存在两种推进路径，请确认：",
            r#"{"action":"ask","question":"本次重构希望采用哪种协作路径？","options":[{"label":"双模型盲出独立方案","description":"隔离初稿背靠背提案","recommended":true},{"label":"单人快通道","description":"直接由后端实现"}]}"#,
        );
        apply_outcome(&conn, &triage1.run_id, &ok_text(&ask_turn)).unwrap();

        let waiting = instructions::get(&conn, &inst1.id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        let pq = waiting.pending_question.expect("应携带结构化待确认问题");
        assert_eq!(pq.question, "本次重构希望采用哪种协作路径？");
        assert_eq!(pq.options.len(), 2);
        assert!(pq.options[0].recommended);

        // 用户点选第一项后直接恢复原阶段（triage），无需绕道 intervention 白烧一轮即可直接发起 independent 讨论！
        let resumed = resume_instruction(&conn, &inst1.id, "supplement", Some("已选择选项：双模型盲出独立方案")).unwrap();
        assert_eq!(resumed.status, "running");
        assert_eq!(resumed.phase, "triage", "回答 ask 后应直接留在原阶段而非绕道 intervention");
        assert!(resumed.pending_question.is_none());
        let after_choice = advance(&conn, &project_id).unwrap().remove(0);
        assert!(after_choice.prompt.contains("已选择选项：双模型盲出独立方案"), "{}", after_choice.prompt);
        apply_outcome(
            &conn,
            &after_choice.run_id,
            &ok_text(&fence(
                "按用户确认启动双模型盲出独立方案。",
                r#"{"action":"discuss","mode":"independent","to":["点子王","后端大师"],"topic":"各自独立给出结算重构方案"}"#,
            )),
        )
        .unwrap();
        assert_eq!(instructions::get(&conn, &inst1.id).unwrap().phase, "discuss");
        stop_instruction(&conn, &project_id).unwrap();
        resume_instruction(&conn, &inst1.id, "abandon", None).unwrap();

        // 2. 开启【长任务免确认推进】（goal_mode == true）：提示词注入免阻断锁，且即便模型仍输出 ask 也自动采纳推荐项留在原阶段直接推进！
        projects::set_goal_mode_enabled(&conn, &project_id, true).unwrap();
        assert!(projects::goal_mode_enabled(&conn, &project_id).unwrap());

        let inst2 = begin_user_instruction(&conn, &project_id, "一镜到底完成全套结算改造").unwrap();
        assert!(inst2.goal_mode);
        let triage2 = advance(&conn, &project_id).unwrap().remove(0);
        assert!(triage2.prompt.contains("长任务免确认推进"), "{}", triage2.prompt);

        let ask_in_goal = fence(
            "尝试提问：",
            r#"{"action":"ask","question":"怎么选？","options":[{"label":"保守路径","description":""},{"label":"激进重构（推荐）","description":"彻底解耦","recommended":true}]}"#,
        );
        apply_outcome(&conn, &triage2.run_id, &ok_text(&ask_in_goal)).unwrap();

        let still_running = instructions::get(&conn, &inst2.id).unwrap();
        assert_eq!(still_running.status, "running", "Goal 免确认模式下 ask 绝不能阻断进入 waiting_user");
        assert_eq!(still_running.phase, "triage", "Goal 自动拍板后应留在原阶段直接允许 assign/discuss");
        assert!(still_running.pending_question.is_none());
        let next_turn = advance(&conn, &project_id).unwrap().remove(0);
        assert!(next_turn.prompt.contains("激进重构（推荐）"), "应自动注入被采纳的推荐选项：{}", next_turn.prompt);
        apply_outcome(
            &conn,
            &next_turn.run_id,
            &ok_text(&fence(
                "按自动选定的激进重构路线直接派工。",
                r#"{"action":"assign","decision":"激进重构解耦","tasks":[{"to":"后端大师","title":"解耦结算","detail":"重写 core.rs"}]}"#,
            )),
        )
        .unwrap();
        assert_eq!(instructions::get(&conn, &inst2.id).unwrap().phase, "execute");
    }
}

