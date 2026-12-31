//! Admission and dispatch for calls to the tools on a chat's own route.

use super::*;
use cortexkit_role_tool_provider::call::{check_versioned_call, VersionedSchemaPin};

impl Handler {
    pub(super) async fn session_tool(
        &self,
        route: &Route,
        call: ToolCallRequest,
        body: &[u8],
        arrived: Instant,
    ) -> Result<Vec<u8>, Refusal> {
        // A tool call acts on the session its route is bound to; a route
        // bound to no session answers the catalog only.
        if route.session.harness == MODULE_LEVEL_HARNESS {
            return Err(Refusal::new(
                codes::ROUTE_UNBOUND,
                format!("`{}` needs a route bound to the session", call.name),
                None,
            ));
        }
        if !call.name.starts_with("ctx_") {
            let error = cortexkit_role_tool_provider::errors::unknown_tool(&call.name);
            return Err(Refusal::new(&error.code, error.message, None));
        }
        // A malformed call key or pin, or a pin naming another tool, is
        // refused before anything runs; a pin ck-mc can no longer honour is
        // refused by name, and the runner records it as the call's result.
        let pin = check_versioned_call(&call)
            .map_err(|error| Refusal::new(&error.code, error.message, error.detail))?;
        let mut versioned_tool = None;
        let expected = || call.schema_pin.as_deref().expect("parsed pin was present");
        match pin {
            Some(VersionedSchemaPin::Tp1(pin)) => {
                if let Err(refused) = crate::catalog::check_pin(&pin) {
                    return Err(Refusal::new(
                        refused.code,
                        format!("{} can no longer honour this call's schema pin", pin.tool),
                        Some(refused.detail),
                    ));
                }
                if let Some(tool) = crate::catalog::definition().tool(&pin.tool) {
                    if crate::catalog::tool_version(tool).major
                        != crate::catalog::LEGACY_TOOL_VERSION.major
                    {
                        return Err(self.tool_major_refusal(route, tool, expected()));
                    }
                }
            }
            Some(VersionedSchemaPin::Tp2(pin)) => {
                versioned_tool = crate::catalog::definition().tool(&pin.tool);
                if let Some(tool) = versioned_tool {
                    if pin.major != crate::catalog::tool_version(tool).major {
                        return Err(self.tool_major_refusal(route, tool, expected()));
                    }
                }
            }
            None => {}
            Some(_) => {
                let error = cortexkit_role_tool_provider::errors::invalid_request(
                    "schema_pin",
                    "unsupported schema pin scheme",
                );
                return Err(Refusal::new(&error.code, error.message, error.detail));
            }
        }
        // A quick question a runner forks off the head carries the role's
        // `fork_id`. Only a tool the catalog marks read-only runs on a fork,
        // and it then changes nothing the person, the head or another session
        // can observe; a malformed marker, or a marker on any other tool, is
        // refused before anything runs. No ck-mc tool ever asks the person,
        // so no fork call is refused for needing approval.
        let fork = fork_call(body, &call.name)?;
        if let Some(text) = versioned_tool
            .and_then(|tool| crate::catalog::unknown_major_argument(tool, &call.arguments))
        {
            let result =
                ToolResult::new(vec![ContentPart::text(crate::tool_output::bounded(text))])
                    .with_error("invalid_arguments");
            return Ok(serde_json::to_vec(&result).expect("answers serialize"));
        }
        let (text, is_error) = match self
            .module
            .tool_at(route, &call.name, call.arguments, fork, arrived)
            .await
        {
            Ok(output) => (output, false),
            Err(ModuleError::Tool(output)) => (output, true),
            Err(other) => return Err(refusal(other)),
        };
        let mut result =
            ToolResult::new(vec![ContentPart::text(crate::tool_output::bounded(text))]);
        if is_error {
            result.is_error = Some(true);
        }
        Ok(serde_json::to_vec(&result).expect("answers serialize"))
    }

    fn tool_major_refusal(
        &self,
        route: &Route,
        tool: &crate::catalog::ToolDefinition,
        expected: &str,
    ) -> Refusal {
        let root = crate::route::memory_folder(route.project.as_ref(), route.workdir.as_deref());
        let config = if route.personal() {
            self.module.personal_catalog_config(route, root)
        } else {
            self.module.catalog_config_for_project(
                root,
                route.project.as_ref().map(|project| project.id.as_str()),
            )
        };
        match crate::catalog::current_major_pin(tool, &config) {
            Ok(current) => {
                let error = cortexkit_role_tool_provider::errors::tool_major_changed(
                    &tool.name, expected, &current,
                );
                Refusal::new(&error.code, error.message, error.detail)
            }
            Err(error) => error.into_refusal(),
        }
    }
}
