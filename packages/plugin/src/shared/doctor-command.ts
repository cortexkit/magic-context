/**
 * The command that diagnoses and repairs a Magic Context install, for every
 * message that tells a person to run the doctor. The doctor ships in the CLI
 * package `@cortexkit/magic-context` (bin `magic-context`); the plugin packages
 * (`@cortexkit/opencode-magic-context`, `@cortexkit/pi-magic-context`) have no
 * executable, so `npx` cannot run a subcommand from them.
 */
export const MAGIC_CONTEXT_DOCTOR_COMMAND = "npx @cortexkit/magic-context@latest doctor";
