//! Harness 规章学习闭环（Learning Loop，0 Token 确定性提炼）：
//! 从项目最近一次团队协作的「用户中途补充 / 客观门禁打回 / 返工记录」中提炼可复用的规章条款草案，
//! 供用户在规章编辑器中审阅后人工确认写入 `.imates/rules/`，绝不静默改写规章。

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::error::AppResult;
use crate::store::instructions;

const MAX_LESSONS: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleLesson {
    pub source: String,
    pub title: String,
    pub clause: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleLessonReport {
    pub instruction_id: Option<String>,
    pub lessons: Vec<RuleLesson>,
    pub suggested_markdown: String,
}

fn compact_text(raw: &str, max_chars: usize) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= max_chars {
        flat
    } else {
        format!("{}…", flat.chars().take(max_chars).collect::<String>())
    }
}

pub fn extract_project_lessons(conn: &Connection, project_id: &str) -> AppResult<RuleLessonReport> {
    let latest_id: Option<String> = conn
        .query_row(
            "SELECT id FROM instructions WHERE project_id = ?1 AND kind = 'team' \
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;

    let Some(instruction_id) = latest_id else {
        return Ok(RuleLessonReport {
            instruction_id: None,
            lessons: Vec::new(),
            suggested_markdown: String::new(),
        });
    };

    let inst = instructions::get(conn, &instruction_id)?;
    let mut lessons: Vec<RuleLesson> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |source: &str, title: String, clause: String| {
        if lessons.len() >= MAX_LESSONS {
            return;
        }
        let key = format!("{source}:{}", clause.trim());
        if !clause.trim().is_empty() && seen.insert(key) {
            lessons.push(RuleLesson {
                source: source.to_string(),
                title,
                clause,
            });
        }
    };

    // 1. 提取运行中用户的中途补充（往往反映首次派工遗漏的业务/合规要求）
    let mut sup_stmt = conn.prepare(
        "SELECT m.content FROM instruction_inputs ii \
         JOIN messages m ON m.id = ii.message_id \
         WHERE ii.instruction_id = ?1 AND ii.kind = 'supplement' \
         ORDER BY ii.created_at ASC",
    )?;
    let supplements: Vec<String> = sup_stmt
        .query_map([&instruction_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for content in supplements {
        let short = compact_text(&content, 160);
        if !short.is_empty() {
            push(
                "用户补充",
                "执行中途追加要求".to_string(),
                format!("同类任务启动前应默认确认并覆盖：{short}"),
            );
        }
    }

    // 2. 提取客观门禁自动打回系统消息（零 Token 捕获漏章节 / 违禁词 / 命令失败）
    let mut gate_stmt = conn.prepare(
        "SELECT content FROM messages \
         WHERE project_id = ?1 AND sender_type = 'system' AND id > ?2 \
         AND (content LIKE '%客观产物核验未通过%' OR content LIKE '%客观产物核验仍未通过%') \
         ORDER BY id ASC",
    )?;
    let gate_msgs: Vec<String> = gate_stmt
        .query_map(rusqlite::params![project_id, inst.source_message_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for msg in gate_msgs {
        let short = compact_text(&msg, 180);
        push(
            "门禁打回",
            "产物客观核验曾触发拦截".to_string(),
            format!("提交前须自检避免再次触发门禁拦截：{short}"),
        );
    }

    // 3. 提取发生过返工的任务记录
    let tasks = instructions::list_tasks(conn, &instruction_id)?;
    for task in tasks {
        if task.rework_count > 0 {
            let mut detail = format!("任务「{}」经历 {} 次返工", task.title, task.rework_count);
            if let Some(verif) = task.verification.as_ref().filter(|v| !v.passed) {
                detail.push_str(&format!("（核验缺口：{}）", compact_text(&verif.summary, 100)));
            }
            push(
                "返工修订",
                task.title.clone(),
                format!("{detail}；后续同类交付前须对照验收口径交叉核对一致后再提交。"),
            );
        }
    }

    let suggested_markdown = if lessons.is_empty() {
        String::new()
    } else {
        let mut lines = vec!["## 近期协作经验沉淀".to_string(), String::new()];
        for lesson in &lessons {
            lines.push(format!("- [{}] {}", lesson.source, lesson.clause));
        }
        lines.join("\n")
    };

    Ok(RuleLessonReport {
        instruction_id: Some(instruction_id),
        lessons,
        suggested_markdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{agents, messages, open_in_memory, projects};

    #[test]
    fn extracts_supplements_gate_bounces_and_reworks_into_reviewable_clauses() {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "金融项目", "", "/tmp/fin").unwrap();
        let leader = agents::create(
            &conn,
            &project.id,
            &agents::NewAgent {
                name: "组长".into(),
                role: "组长".into(),
                persona: "## 定位\n组长\n## 职责\n派工\n## 边界\n不代写\n## 工作风格\n果断".into(),
                cli: "codex".into(),
                model: None,
                is_leader: true,
                reasoning_effort: None,
                execution_permission: None,
            },
        )
        .unwrap();
        let src = messages::insert(&conn, &project.id, "user", None, "instruction", "写投研快报").unwrap();
        let inst = instructions::insert_instruction(&conn, &project.id, src.id, "team", None, "review").unwrap();
        let sup_msg = messages::insert(&conn, &project.id, "user", None, "chat", "请补充汇率与关税敏感性章节").unwrap();
        instructions::enqueue_input(&conn, &inst.id, sup_msg.id, "supplement", None).unwrap();
        messages::insert(
            &conn,
            &project.id,
            "system",
            None,
            "system",
            "任务「写投研快报」客观产物核验未通过（缺少：不构成任何投资建议），已自动退回成员补齐。",
        )
        .unwrap();
        let batch = instructions::insert_batch(
            &conn,
            &inst.id,
            Some(&leader.id),
            "派工",
            &[instructions::NewTask {
                assignee_agent_id: leader.id.clone(),
                title: "写投研快报".into(),
                detail: "撰写".into(),
                replaces_task_id: None,
                deliverables: None,
            }],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET rework_count = 1 WHERE id = ?1", [&batch.tasks[0].id])
            .unwrap();

        let report = extract_project_lessons(&conn, &project.id).unwrap();
        assert_eq!(report.instruction_id.as_deref(), Some(inst.id.as_str()));
        assert_eq!(report.lessons.len(), 3);
        assert_eq!(report.lessons[0].source, "用户补充");
        assert_eq!(report.lessons[1].source, "门禁打回");
        assert_eq!(report.lessons[2].source, "返工修订");
        assert!(report.suggested_markdown.contains("## 近期协作经验沉淀"));
        assert!(report.suggested_markdown.contains("汇率与关税敏感性"));
    }

    #[test]
    fn returns_empty_lessons_for_clean_project() {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "空白项目", "", "/tmp/empty").unwrap();
        let report = extract_project_lessons(&conn, &project.id).unwrap();
        assert!(report.instruction_id.is_none());
        assert!(report.lessons.is_empty());
        assert!(report.suggested_markdown.is_empty());
    }

    #[test]
    fn scopes_gate_messages_by_source_message_id_and_captures_still_failed() {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "合规项目", "", "/tmp/comp").unwrap();
        // 旧指令与同毫秒内产生的旧门禁消息
        let old_src = messages::insert(&conn, &project.id, "user", None, "instruction", "旧指令").unwrap();
        let _old_inst = instructions::insert_instruction(&conn, &project.id, old_src.id, "team", None, "review").unwrap();
        messages::insert(
            &conn,
            &project.id,
            "system",
            None,
            "system",
            "任务「旧任务」客观产物核验未通过（旧缺口），已自动退回成员补齐。",
        )
        .unwrap();
        conn.execute("UPDATE instructions SET status = 'completed'", []).unwrap();

        // 新指令（可能与旧消息同毫秒 created_at，但 source_message_id 严格更大）
        let new_src = messages::insert(&conn, &project.id, "user", None, "instruction", "新指令").unwrap();
        let new_inst = instructions::insert_instruction(&conn, &project.id, new_src.id, "team", None, "review").unwrap();
        messages::insert(
            &conn,
            &project.id,
            "system",
            None,
            "system",
            "任务「新任务」客观产物核验仍未通过且已达返工上限（缺少免责声明），移交组长裁决。",
        )
        .unwrap();

        let report = extract_project_lessons(&conn, &project.id).unwrap();
        assert_eq!(report.instruction_id.as_deref(), Some(new_inst.id.as_str()));
        assert_eq!(report.lessons.len(), 1);
        assert_eq!(report.lessons[0].source, "门禁打回");
        assert!(report.lessons[0].clause.contains("新任务"));
        assert!(!report.lessons[0].clause.contains("旧任务"));
    }
}
