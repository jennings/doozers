//! The settings of a remote MCP server, as a form lists them.

use doozers_types::InstanceField;

/// The settings of an instance of the built-in `mcp` toolset, a remote MCP server: the keys of a
/// remote [`ToolsetSpec`] that an instance sets, under the same dotted names.
///
/// - `url` and `insecure`, which allows plain `http` to a host other than this machine.
/// - How to authenticate, by which keys are set: none; a bearer token (`auth.bearer`, a secret);
///   HTTP basic authentication (`auth.basic.username` and `auth.basic.password`, a secret); or
///   OAuth, where each user connects their own account (`auth.oauth.client_id`,
///   `auth.oauth.client_secret`, a secret, and `auth.oauth.scopes`), each optional. `auth` is the
///   group the others live in, so there is no field for the method itself.
/// - `deadline` and `parallel`, how long one tool call may run and whether the tools are
///   parallel-safe.
///
/// [`ToolsetSpec`]: crate::config::ToolsetSpec
pub fn instance_fields() -> Vec<InstanceField> {
    vec![
        InstanceField::string("url")
            .label("URL")
            .help(
                "The address of the server's streamable HTTP endpoint, e.g. \
                 `https://example.com/mcp`.",
            )
            .required(),
        InstanceField::boolean("insecure")
            .label("Allow plain HTTP")
            .help("Allows `http` to a host other than this machine. Anyone on the path can read and change what is sent.")
            .default_value(false),
        InstanceField::string("auth.bearer")
            .label("Bearer token")
            .help(
                "Sent as `Authorization: Bearer <token>`. Leave it empty for a server that needs \
                 no credentials or signs each user in with OAuth.",
            )
            .secret(),
        InstanceField::string("auth.basic.username")
            .label("Basic auth user name")
            .help("Sent with the password as HTTP basic authentication. Can't contain `:`."),
        InstanceField::string("auth.basic.password")
            .label("Basic auth password")
            .help("Needs a user name.")
            .secret(),
        InstanceField::string("auth.oauth.client_id")
            .label("OAuth client ID")
            .help(
                "For a server where each user signs in with OAuth. Leave it empty to register a \
                 client with the server.",
            ),
        InstanceField::string("auth.oauth.client_secret")
            .label("OAuth client secret")
            .help("Needs a client ID.")
            .secret(),
        InstanceField::string_list("auth.oauth.scopes")
            .label("OAuth scopes")
            .help("The scopes to ask for."),
        InstanceField::duration("deadline")
            .label("Call deadline")
            .help("How long one tool call may run, e.g. `90s`, before it is cancelled.")
            .default_value("5m"),
        InstanceField::boolean("parallel")
            .label("Parallel tools")
            .help("Every tool of the server is safe to run in parallel with the others.")
            .default_value(false),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use doozers_types::{check_fields, validate_settings};
    use serde_json::{Value, json};

    use super::*;
    use crate::config::{DEFAULT_TOOL_DEADLINE, ToolsetSpec};

    /// The dotted paths of the leaves of `value`.
    fn paths(value: &Value, prefix: &str, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(object) => {
                for (name, inner) in object {
                    paths(inner, &format!("{prefix}{name}."), out);
                }
            }
            _ => {
                out.insert(prefix.trim_end_matches('.').to_owned());
            }
        }
    }

    #[test]
    fn the_fields_are_the_settings_of_a_remote_spec_under_its_own_names() {
        let fields = instance_fields();
        check_fields(&fields).unwrap();
        let secrets: Vec<&str> = fields
            .iter()
            .filter(|f| f.secret)
            .map(|f| f.key.as_str())
            .collect();
        assert_eq!(
            secrets,
            [
                "auth.bearer",
                "auth.basic.password",
                "auth.oauth.client_secret"
            ]
        );
        let required: Vec<&str> = fields
            .iter()
            .filter(|f| f.required)
            .map(|f| f.key.as_str())
            .collect();
        assert_eq!(required, ["url"]);

        // The three ways to authenticate, with every other setting set. The settings are the keys
        // of a spec, so the spec reads them as they are.
        let bearer = json!({
            "url": "https://example.com/mcp",
            "insecure": true,
            "auth": { "bearer": "t0ken" },
            "deadline": "90s",
            "parallel": true,
        });
        let basic = json!({
            "url": "https://example.com/mcp",
            "auth": { "basic": { "username": "giles", "password": "hunter2" } },
        });
        let oauth = json!({
            "url": "https://example.com/mcp",
            "auth": { "oauth": {
                "client_id": "doozers",
                "client_secret": "s3cret",
                "scopes": ["read", "write"],
            } },
        });
        let mut covered = BTreeSet::new();
        for settings in [&bearer, &basic, &oauth] {
            assert_eq!(validate_settings(&fields, settings), Ok(()), "{settings}");
            let spec = ToolsetSpec::from_json(&settings.to_string()).unwrap();
            assert_eq!(spec.url.as_deref(), settings["url"].as_str());
            assert_eq!(spec.auth.is_some(), settings.get("auth").is_some());
            paths(settings, "", &mut covered);
        }
        let declared: BTreeSet<String> = fields.iter().map(|f| f.key.clone()).collect();
        assert_eq!(covered, declared, "every declared key is a key of a spec");

        // A server that needs no credentials sets only its URL.
        let url_only = json!({ "url": "https://example.com/mcp" });
        assert_eq!(validate_settings(&fields, &url_only), Ok(()));
        // The declared defaults are the spec's.
        let deadline = fields.iter().find(|f| f.key == "deadline").unwrap();
        assert_eq!(
            doozers_types::parse_duration(deadline.default.as_ref().unwrap().as_str().unwrap()),
            Ok(DEFAULT_TOOL_DEADLINE)
        );
    }

    #[test]
    fn a_missing_url_and_values_of_the_wrong_shape_are_refused_without_their_values() {
        let fields = instance_fields();
        let refused = |settings: Value| -> Vec<String> {
            validate_settings(&fields, &settings)
                .unwrap_err()
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(
            refused(json!({ "auth": { "bearer": "t0ken" } })),
            ["url: is required"]
        );
        assert_eq!(
            refused(json!({ "url": 5, "auth": { "bearer": 7, "token": "t0ken" }, "deadline": 90 })),
            [
                "url: must be a string",
                "auth.bearer: must be a string",
                "deadline: must be a duration such as \"30s\", \"10m\", or \"1h30m\" (ms, s, m, h, d)",
                "auth.token: is not a setting of this plugin",
            ]
        );
        // `auth` holds settings, it isn't one.
        assert_eq!(
            refused(json!({ "url": "https://x", "auth": "bearer" })),
            ["auth: must be a table of settings"]
        );
    }
}
