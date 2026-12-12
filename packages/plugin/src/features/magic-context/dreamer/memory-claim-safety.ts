import { V2_MEMORY_CATEGORIES } from "../memory/constants";

const POLICY_SENTENCE_START =
    /(?:^|[.!?]\s+|\n\s*)(?:[-*]\s+|\d+[.)]\s+)?(?:you\s+|we\s+)?(?:must(?:\s+not)?|never|always|do\s+not|don't|shall\s+not)\b/i;
const ACTOR_POLICY =
    /\b(?:you|we|agents?|masons?|workers?|operators?|users?|maintainers?)\s+(?:must(?:\s+not)?|should(?:\s+not)?|need\s+to|shall(?:\s+not)?|cannot|can't|may\s+not)\b/i;
const BEHAVIORAL_WHEN_CLAUSE =
    /\bwhen\s+(?:you(?:'re|\s+are)?|we(?:'re|\s+are)?|told|asked|requested|working|debugging|reviewing|checking|verifying|investigating|using|running|editing|changing)\b/i;
const WORKFLOW_IMPERATIVE =
    /(?:^|[.!?]\s+|\n\s*)(?:[-*]\s+|\d+[.)]\s+)?(?:please\s+)?(?:run|use|check|ask|avoid|prefer|ensure|keep|follow|brief|report|inspect|search|open|read|review|validate|confirm|delegate|stop|start|remember)\b/i;
const DECISION_AUTHORITY =
    /\b(?:the\s+)?(?:user|operator|maintainer|owner)\s+(?:decides|chooses|approves|has\s+(?:the\s+)?final\s+say)\b/i;
// Chinese has no whitespace boundary after a modal. Require a clause start instead:
// a modal after a technical subject (e.g. 参数必须为整数) is not a workflow rule.
const CHINESE_DIRECTIVE =
    /(?:^|[。！？；，\n]|(?<!错误|錯誤|错误消息|錯誤訊息|错误信息|錯誤信息|报错|報錯|错误提示|錯誤提示)[：:])\s*(?:[-*•]|\d+[.)、])?\s*[请請]?(?:必[须須]|[务務]必|不得|禁止|[严嚴]禁|切勿|不要|(?:用[户戶]|使用者)明[确確]要求)[^\S\r\n]*[^\s。！？；：，]/u;

/**
 * Recognize only explicit workflow language in PROJECT_RULES. The gate protects
 * process directives whose truth lives in team behavior, not repository code:
 * policy modals tied to people, behavioral "when" clauses, workflow imperatives,
 * and decision-authority statements. Declarative implementation claims such as
 * "binds use spread args" deliberately remain outside the gate and verifiable.
 */
export function isDirectiveShapedProjectRule(category: string, content: string): boolean {
    if (category !== V2_MEMORY_CATEGORIES[0]) return false;
    const text = content.trim();
    if (!text) return false;
    return (
        POLICY_SENTENCE_START.test(text) ||
        ACTOR_POLICY.test(text) ||
        BEHAVIORAL_WHEN_CLAUSE.test(text) ||
        WORKFLOW_IMPERATIVE.test(text) ||
        DECISION_AUTHORITY.test(text) ||
        CHINESE_DIRECTIVE.test(text)
    );
}
