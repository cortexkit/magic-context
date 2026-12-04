import { COMMAND_HELP, HELP_OPTION } from "./cli-help";

type CommandToken =
    | {
          kind: "option";
          raw: string;
          name: string;
          takesValue: boolean;
          value?: string;
          followedByDash: boolean;
      }
    | { kind: "unknown" | "argument" | "switch-value"; raw: string };

export function commandTokens(path: string, args: readonly string[]): CommandToken[] {
    const options = new Map<string, boolean>();
    // Help labels carry aliases and value placeholders, so there is no separate
    // allowlist to update when an option is added or removed.
    for (const label of [HELP_OPTION, ...Object.keys(COMMAND_HELP[path]?.options ?? {})]) {
        for (const alias of label.split(", ")) {
            const [name, value] = alias.split(" ");
            options.set(name, value !== undefined);
        }
    }
    // A selector written as part of the command path can also occur after its options.
    const selector = path.split(" ").at(-1);
    if (selector?.startsWith("-")) options.set(selector, false);

    const tokens: CommandToken[] = [];
    for (let i = 0; i < args.length; i++) {
        const raw = args[i];
        if (!raw.startsWith("-")) {
            tokens.push({ kind: "argument", raw });
            continue;
        }
        const equals = raw.indexOf("=");
        const name = equals < 0 ? raw : raw.slice(0, equals);
        const takesValue = options.get(name);
        if (takesValue === undefined) tokens.push({ kind: "unknown", raw });
        else if (!takesValue && equals >= 0) tokens.push({ kind: "switch-value", raw });
        else {
            let value: string | undefined;
            let followedByDash = false;
            if (takesValue) {
                if (equals >= 0) value = raw.slice(equals + 1);
                // Don't swallow the next option when the user omitted a value.
                else if (args[i + 1]?.startsWith("-")) followedByDash = true;
                else value = args[++i];
            }
            tokens.push({ kind: "option", raw, name, takesValue, value, followedByDash });
        }
    }
    return tokens;
}

export function findOption(tokens: readonly CommandToken[], name: string) {
    return tokens.find(
        (token): token is Extract<CommandToken, { kind: "option" }> =>
            token.kind === "option" && token.name === name,
    );
}
