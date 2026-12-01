import type { AgentInput, PersonaTemplate, RuleDoc } from "../types";

export interface IndustryMemberPreset {
  name: string;
  role: string;
  templateRole: string;
  isLeader: boolean;
}

export interface IndustryPack {
  id: string;
  name: string;
  tagline: string;
  sampleProjectName: string;
  sampleDescription: string;
  ruleFilenames: string[];
  members: IndustryMemberPreset[];
}

export const INDUSTRY_PACKS: IndustryPack[] = [
  {
    id: "software",
    name: "软件研发",
    tagline: "开发 + 测试门禁",
    sampleProjectName: "订单计价核心模块",
    sampleDescription: "明确需求规格、实现核心功能与自动化单元测试，并输出客户验收清单。",
    ruleFilenames: ["协作规范.md", "开发规范.md"],
    members: [
      { name: "技术组长", role: "组长", templateRole: "组长", isLeader: true },
      { name: "研发工程师", role: "开发", templateRole: "开发", isLeader: false },
      { name: "测试工程师", role: "测试", templateRole: "测试", isLeader: false },
    ],
  },
  {
    id: "ecommerce",
    name: "电商运营",
    tagline: "广告法 + 毛利红线",
    sampleProjectName: "双12爆品大促策划",
    sampleDescription: "基于商品成本表制定阶梯满减定价方案与主会场文案，严守广告法与毛利率红线。",
    ruleFilenames: ["协作规范.md", "电商合规规范.md"],
    members: [
      { name: "运营总监", role: "组长", templateRole: "组长", isLeader: true },
      { name: "定价运营", role: "运营", templateRole: "运营", isLeader: false },
      { name: "活动文案", role: "撰稿", templateRole: "撰稿", isLeader: false },
    ],
  },
  {
    id: "healthcare",
    name: "医疗科普",
    tagline: "医疗合规 + 交叉审校",
    sampleProjectName: "慢病居家用药安全科普",
    sampleDescription: "面向社区患者撰写严谨通俗的用药安全科普手册，严格核查禁忌警示与免责声明。",
    ruleFilenames: ["协作规范.md", "医疗科普合规规范.md"],
    members: [
      { name: "科普主编", role: "组长", templateRole: "组长", isLeader: true },
      { name: "医学撰稿", role: "撰稿", templateRole: "撰稿", isLeader: false },
      { name: "合规药师", role: "合规官", templateRole: "合规官", isLeader: false },
    ],
  },
  {
    id: "finance",
    name: "金融投研",
    tagline: "口径透明 + 风控复算",
    sampleProjectName: "行业专题投研快报",
    sampleDescription: "基于跟踪数据测算成本毛利与敏感性情景，由风控独立复算口径并核验合规披露。",
    ruleFilenames: ["协作规范.md", "金融投研合规规范.md"],
    members: [
      { name: "研究总监", role: "组长", templateRole: "组长", isLeader: true },
      { name: "行业研究员", role: "研究员", templateRole: "研究员", isLeader: false },
      { name: "合规风控", role: "合规官", templateRole: "合规官", isLeader: false },
    ],
  },
  {
    id: "legal",
    name: "企业法务",
    tagline: "条款审查 + 修订对照",
    sampleProjectName: "外包服务协议审查",
    sampleDescription: "站在甲方视角排查知识产权、验收陷阱与违约赔偿上限，输出可直接替换的修订条款。",
    ruleFilenames: ["协作规范.md", "法务合同审查规范.md"],
    members: [
      { name: "法务总监", role: "组长", templateRole: "组长", isLeader: true },
      { name: "主办律师", role: "法务", templateRole: "法务", isLeader: false },
      { name: "合规复核", role: "合规官", templateRole: "合规官", isLeader: false },
    ],
  },
  {
    id: "edtech",
    name: "教培内容",
    tagline: "零黑话 + 实操模板",
    sampleProjectName: "AI 办公提效实战课",
    sampleDescription: "面向零编程基础职场人打造 45 分钟实战教案，附带可直接复制的模板与课后带走清单。",
    ruleFilenames: ["协作规范.md", "教培课程设计规范.md"],
    members: [
      { name: "教研总监", role: "组长", templateRole: "组长", isLeader: true },
      { name: "教案主笔", role: "教研", templateRole: "教研", isLeader: false },
      { name: "内容审校", role: "审校", templateRole: "审校", isLeader: false },
    ],
  },
];

export function buildPackRules(pack: IndustryPack, ruleTemplates: RuleDoc[]): RuleDoc[] {
  const picked = pack.ruleFilenames
    .map((filename) => ruleTemplates.find((rule) => rule.filename === filename))
    .filter((rule): rule is RuleDoc => Boolean(rule));
  return picked.length > 0 ? picked : ruleTemplates.filter((rule) => rule.filename === "协作规范.md");
}

export function buildPackAgents(
  pack: IndustryPack,
  personaTemplates: PersonaTemplate[],
  defaultCli: string,
): AgentInput[] {
  const fallbackPersona = personaTemplates[0]?.persona ?? "";
  return pack.members.map((member) => {
    const matched = personaTemplates.find((tpl) => tpl.role === member.templateRole);
    return {
      name: member.name,
      role: member.role,
      persona: matched?.persona ?? fallbackPersona,
      cli: defaultCli,
      model: null,
      reasoningEffort: null,
      executionPermission: null,
      isLeader: member.isLeader,
    };
  });
}
