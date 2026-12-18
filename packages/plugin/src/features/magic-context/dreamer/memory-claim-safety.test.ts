import { describe, expect, test } from "bun:test";

import { isDirectiveShapedProjectRule } from "./memory-claim-safety";

describe("isDirectiveShapedProjectRule", () => {
    test("recognizes explicit workflow shapes in PROJECT_RULES", () => {
        const directives = [
            "When told to check a cache bust, run scripts/analyze-cache-busts.ts first.",
            "Always inspect the generated manifest before reasoning by hand.",
            "Use the audit tool first, then brief workers with its output.",
            "We must ask the operator before changing the public contract.",
            "The user decides whether release evidence is sufficient.",
        ];

        for (const content of directives) {
            expect(isDirectiveShapedProjectRule("PROJECT_RULES", content)).toBe(true);
        }
    });

    test("recognizes Chinese workflow clauses without protecting technical facts", () => {
        for (const text of [
            "必须先核验备份。",
            "必须 `bun test` 通过后再提交。",
            "发布规则：禁止推送未审核的提交。",
            "注意：禁止推送未审核的提交。",
            "提交前：必须先运行测试。",
            "接口返回错误：禁止访问。不要绕过权限检查。",
            "发布规则：未经批准，不要重启共享服务。",
            "部署结束。请务必检查日志！",
            "- 禁止把密钥写入日志。",
            "说明\n2. 不得擅自推送。",
            "用户明确要求先审核再发布。",
            "未經許可，不得重新啟動服務。",
        ]) {
            expect(isDirectiveShapedProjectRule("PROJECT_RULES", text)).toBe(true);
            expect(isDirectiveShapedProjectRule("ARCHITECTURE", text)).toBe(false);
        }
        for (const text of [
            "API 的参数必须为整数。",
            "接口返回错误：参数不得为空。",
            "接口返回错误：禁止访问。",
            "错误消息： 禁止访问。",
            "錯誤訊息：禁止訪問。",
            "必须   。",
            "模块名包含‘禁止’两个字。",
            "日志显示用户要求字段缺失。",
            "未授权请求返回 403。",
            "The label contains the word must.",
        ]) {
            expect(isDirectiveShapedProjectRule("PROJECT_RULES", text)).toBe(false);
        }
    });

    test("leaves declarative code facts and other categories verifiable", () => {
        expect(
            isDirectiveShapedProjectRule(
                "PROJECT_RULES",
                "binds use spread args when invoking registered callbacks.",
            ),
        ).toBe(false);
        expect(
            isDirectiveShapedProjectRule(
                "CONSTRAINTS",
                "Always pass spread args when invoking registered callbacks.",
            ),
        ).toBe(false);
    });
});
