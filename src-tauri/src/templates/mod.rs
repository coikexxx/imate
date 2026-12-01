use serde::Serialize;

use crate::rules::RuleDoc;

/// 预设角色的人设模板。
#[derive(Debug, Clone, Serialize)]
pub struct PersonaTemplate {
    pub role: String,
    pub persona: String,
}

const RULES: [(&str, &str); 9] = [
    ("协作规范.md", include_str!("rules/collaboration.md")),
    ("开发规范.md", include_str!("rules/development.md")),
    ("设计规范.md", include_str!("rules/design.md")),
    ("写作规范.md", include_str!("rules/writing.md")),
    ("电商合规规范.md", include_str!("rules/ecommerce.md")),
    ("医疗科普合规规范.md", include_str!("rules/healthcare.md")),
    ("金融投研合规规范.md", include_str!("rules/finance.md")),
    ("法务合同审查规范.md", include_str!("rules/legal.md")),
    ("教培课程设计规范.md", include_str!("rules/edtech.md")),
];

const PERSONAS: [(&str, &str); 11] = [
    ("组长", include_str!("personas/leader.md")),
    ("产品", include_str!("personas/product.md")),
    ("开发", include_str!("personas/developer.md")),
    ("测试", include_str!("personas/tester.md")),
    ("撰稿", include_str!("personas/writer.md")),
    ("审校", include_str!("personas/reviewer.md")),
    ("运营", include_str!("personas/operations.md")),
    ("合规官", include_str!("personas/compliance.md")),
    ("研究员", include_str!("personas/analyst.md")),
    ("法务", include_str!("personas/legal.md")),
    ("教研", include_str!("personas/instructor.md")),
];

pub fn rule_templates() -> Vec<RuleDoc> {
    RULES
        .iter()
        .map(|(filename, content)| RuleDoc {
            filename: filename.to_string(),
            content: content.to_string(),
        })
        .collect()
}

pub fn persona_templates() -> Vec<PersonaTemplate> {
    PERSONAS
        .iter()
        .map(|(role, persona)| PersonaTemplate {
            role: role.to_string(),
            persona: persona.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{persona, rules};

    #[test]
    fn rule_templates_have_expected_valid_filenames() {
        let templates = rule_templates();
        let names: Vec<&str> = templates.iter().map(|t| t.filename.as_str()).collect();
        assert_eq!(
            names,
            [
                "协作规范.md",
                "开发规范.md",
                "设计规范.md",
                "写作规范.md",
                "电商合规规范.md",
                "医疗科普合规规范.md",
                "金融投研合规规范.md",
                "法务合同审查规范.md",
                "教培课程设计规范.md",
            ]
        );
        for template in &templates {
            rules::validate_filename(&template.filename).unwrap();
            assert!(template.content.trim().starts_with("# "));
        }
    }

    #[test]
    fn persona_templates_cover_all_roles_and_are_valid() {
        let templates = persona_templates();
        let roles: Vec<&str> = templates.iter().map(|t| t.role.as_str()).collect();
        assert_eq!(
            roles,
            ["组长", "产品", "开发", "测试", "撰稿", "审校", "运营", "合规官", "研究员", "法务", "教研"]
        );
        for template in &templates {
            persona::validate(&template.persona)
                .unwrap_or_else(|e| panic!("{} 的模板不合法：{e}", template.role));
        }
    }
}
