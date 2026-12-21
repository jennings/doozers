//! The tool picker of the agent forms: a checkbox for each core tool and one for each configured
//! toolset, in place of typing the `tools` list.
//!
//! `agent.toml` keeps `tools` as a list of names and globs. A checkbox stands for one entry:
//! a core tool's name (`memory_add`), `<instance>__*` for a toolset as a whole, or
//! `my_<instance>__*` for one of the MCP servers its owner added. A user's agent, and only it, has
//! a box for each of its owner's own servers. Any other entry (`github__create_*`, `memory*`, a
//! toolset that is no longer configured) has no checkbox. It stays in the form's "Other tools"
//! text, so saving never drops it.
//!
//! A checkbox that an entry in "Other tools" already covers is [`ToolState::Via`]: shown ticked
//! and disabled, since unticking it would change nothing. [`compose`] leaves such a tool out of
//! the checkbox part of the list, so the entry that allows it is the only one.

use std::collections::BTreeSet;

use doozers_types::UserId;

use crate::agent_loop::glob;
use crate::config::Config;
use crate::registry::{is_environment_tool, prefixed_name, prefixed_name_of};

/// What each core tool does, for the form. Sorted like
/// [`CORE_TOOLS`](crate::registry::CORE_TOOLS), which a test checks. The environment tools
/// ([`ENVIRONMENT_TOOLS`](crate::registry::ENVIRONMENT_TOOLS)) end with what they need: an agent
/// is offered them only with an environment (a test checks that each says so).
const CORE_TOOL_NOTES: [(&str, &str); 19] = [
    (
        "bash",
        "Run a shell command in its environment. Needs an environment.",
    ),
    (
        "edit",
        "Replace text in a file in its environment. Needs an environment.",
    ),
    (
        "environment_create",
        "Create its environment workspace. Needs an environment.",
    ),
    (
        "environment_delete",
        "Delete its environment workspace. Needs an environment.",
    ),
    (
        "environment_plugins",
        "List the environments it can use. Needs an environment.",
    ),
    (
        "environment_reset",
        "Replace its workspace with a new one. Needs an environment.",
    ),
    (
        "environment_status",
        "Show its environment workspace. Needs an environment.",
    ),
    (
        "find",
        "Find files in its environment. Needs an environment.",
    ),
    (
        "grep",
        "Search file contents in its environment. Needs an environment.",
    ),
    ("load_skill", "Load a skill's instructions."),
    ("memory_add", "Remember something new."),
    ("memory_edit", "Change a memory."),
    ("memory_forget", "Delete a memory."),
    ("memory_recall", "Search the memories it can see."),
    ("memory_search", "Search the text of earlier conversations."),
    (
        "read",
        "Read a file in its environment. Needs an environment.",
    ),
    ("schedule", "Schedule prompts for itself to run later."),
    ("send_attachment", "Send a file to the conversation."),
    (
        "write",
        "Write a file in its environment. Needs an environment.",
    ),
];

/// What a toolset's checkbox says about it.
const TOOLSET_NOTE: &str = "Every tool of this toolset.";

/// What the checkbox of a user's own MCP server says about it.
const OWN_TOOLSET_NOTE: &str = "Every tool of this MCP server of yours.";

/// Whether a tool is allowed, as its checkbox shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolState {
    /// Not allowed.
    Off,
    /// Allowed by its own checkbox.
    On,
    /// Allowed by this entry of "Other tools", which the checkbox can't undo.
    Via(String),
}

/// One checkbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChoice {
    /// The `tools` entry the checkbox stands for: `memory_add`, or `github__*`.
    pub value: String,
    /// What the tool, or the toolset's tools, do.
    pub note: &'static str,
    /// Whether it is allowed.
    pub state: ToolState,
}

impl ToolChoice {
    /// Whether the checkbox is ticked: the tool is allowed, by this box or another entry.
    pub fn is_on(&self) -> bool {
        self.state != ToolState::Off
    }

    /// The entry of "Other tools" that allows the tool, if it is the reason it is ticked.
    pub fn via(&self) -> Option<&str> {
        match &self.state {
            ToolState::Via(glob) => Some(glob),
            _ => None,
        }
    }

    /// Whether the tool works only in an environment: an agent without one isn't offered it (see
    /// [`EnvironmentPicker`](super::EnvironmentPicker)).
    pub fn needs_environment(&self) -> bool {
        is_environment_tool(&self.value)
    }
}

/// The checkboxes of a form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPicker {
    /// The core tools, sorted by name.
    pub core: Vec<ToolChoice>,
    /// The configured toolsets, sorted by instance name.
    pub toolsets: Vec<ToolChoice>,
    /// The MCP servers the agent's owner added, sorted by name. Empty for a global agent.
    pub own_toolsets: Vec<ToolChoice>,
}

/// The entries of the core tools' checkboxes, with their notes.
fn core_entries() -> impl Iterator<Item = (String, &'static str)> {
    CORE_TOOL_NOTES
        .iter()
        .map(|(name, note)| ((*name).to_owned(), *note))
}

/// The entries of the toolsets' checkboxes: one `<instance>__*` for each configured toolset.
fn toolset_entries(config: &Config) -> impl Iterator<Item = (String, &'static str)> {
    config
        .toolsets
        .keys()
        .map(|instance| (prefixed_name(instance, "*"), TOOLSET_NOTE))
}

/// The entries of the checkboxes of `owner`'s own MCP servers: one `my_<instance>__*` for each.
/// There are none without an owner.
fn own_entries<'a>(
    config: &'a Config,
    owner: Option<&'a UserId>,
) -> impl Iterator<Item = (String, &'static str)> + 'a {
    owner.into_iter().flat_map(move |owner| {
        config
            .user_toolsets
            .keys()
            .filter(move |(user, _)| user == owner)
            .map(|(user, instance)| {
                (
                    prefixed_name_of(Some(user), instance, "*"),
                    OWN_TOOLSET_NOTE,
                )
            })
    })
}

/// Every entry that has a checkbox, in the picker's order.
fn entries<'a>(
    config: &'a Config,
    owner: Option<&'a UserId>,
) -> impl Iterator<Item = (String, &'static str)> + 'a {
    core_entries()
        .chain(toolset_entries(config))
        .chain(own_entries(config, owner))
}

impl ToolPicker {
    /// The checkboxes for `picked` (the ticked entries) and `other` (the "Other tools" entries).
    /// `picked` holds entries as [`ToolChoice::value`] has them; any that has no checkbox is
    /// ignored.
    pub fn new(
        config: &Config,
        owner: Option<&UserId>,
        picked: &BTreeSet<String>,
        other: &[String],
    ) -> Self {
        let choose = |(value, note): (String, &'static str)| {
            let state = match other.iter().find(|entry| glob::matches(entry, &value)) {
                Some(entry) => ToolState::Via(entry.clone()),
                None if picked.contains(&value) => ToolState::On,
                None => ToolState::Off,
            };
            ToolChoice { value, note, state }
        };
        Self {
            core: core_entries().map(choose).collect(),
            toolsets: toolset_entries(config).map(choose).collect(),
            own_toolsets: own_entries(config, owner).map(choose).collect(),
        }
    }
}

/// Splits an agent's `tools` into the entries that have a checkbox and the rest, in the order
/// they were written. `owner` is the agent's owner, if it has one.
pub fn split(
    config: &Config,
    owner: Option<&UserId>,
    tools: &[String],
) -> (BTreeSet<String>, Vec<String>) {
    let known: BTreeSet<String> = entries(config, owner).map(|(value, _)| value).collect();
    let mut picked = BTreeSet::new();
    let mut other: Vec<String> = Vec::new();
    for tool in tools {
        if known.contains(tool.as_str()) {
            picked.insert(tool.clone());
        } else if !other.contains(tool) {
            other.push(tool.clone());
        }
    }
    (picked, other)
}

/// The `tools` list for the ticked checkboxes and the "Other tools" entries: the checkboxes in
/// the picker's order (a tool that an "Other tools" entry covers already is left out), then the
/// other entries as written, without repeats. `owner` is the agent's owner, if it has one.
pub fn compose(
    config: &Config,
    owner: Option<&UserId>,
    picked: &BTreeSet<String>,
    other: &[String],
) -> Vec<String> {
    let mut tools: Vec<String> = entries(config, owner)
        .map(|(value, _)| value)
        .filter(|value| {
            picked.contains(value) && !other.iter().any(|entry| glob::matches(entry, value))
        })
        .collect();
    for entry in other {
        if !tools.contains(entry) {
            tools.push(entry.clone());
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LoadOptions;
    use crate::config::test_toolsets::run_plugins;
    use crate::paths::DataRoot;
    use crate::registry::CORE_TOOLS;
    use std::path::Path;

    /// A configuration with these toolsets and nothing else.
    fn config(toolsets: &[&str]) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        let mut text = String::from("[owner]\nidentities = [\"web:owner\"]\n[channel.web]\n");
        for name in toolsets {
            text.push_str(&format!("[toolset.{name}]\ncommand = \"/x\"\n"));
        }
        std::fs::write(root.config_file(), text).unwrap();
        let mut config = Config::load_with(
            &root,
            &LoadOptions {
                env: &|_| None,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        run_plugins(&mut config);
        config
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn every_core_tool_has_one_note_in_order() {
        let names: Vec<&str> = CORE_TOOL_NOTES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, CORE_TOOLS);
    }

    #[test]
    fn the_environment_tools_say_they_need_an_environment_and_no_other_tool_does() {
        for (name, note) in CORE_TOOL_NOTES {
            assert_eq!(
                note.ends_with(" Needs an environment."),
                is_environment_tool(name),
                "{name}: {note}"
            );
        }
        let picker = ToolPicker::new(&config(&[]), None, &set(&[]), &[]);
        let needing: Vec<&str> = picker
            .core
            .iter()
            .filter(|tool| tool.needs_environment())
            .map(|tool| tool.value.as_str())
            .collect();
        assert_eq!(needing, crate::registry::ENVIRONMENT_TOOLS);
    }

    #[test]
    fn split_keeps_what_has_no_checkbox() {
        let config = config(&["github"]);
        let tools = strings(&[
            "memory_add",
            "github__create_*",
            "github__*",
            "memory*",
            "gone__*",
            "memory*",
        ]);
        let (picked, other) = split(&config, None, &tools);
        assert_eq!(picked, set(&["memory_add", "github__*"]));
        assert_eq!(other, ["github__create_*", "memory*", "gone__*"]);
    }

    #[test]
    fn composing_what_was_split_gives_the_tools_back() {
        let config = config(&["github", "files"]);
        let tools = strings(&["memory_add", "files__*", "github__create_*", "gone__*"]);
        let (picked, other) = split(&config, None, &tools);
        assert_eq!(
            compose(&config, None, &picked, &other),
            ["memory_add", "files__*", "github__create_*", "gone__*"]
        );
    }

    #[test]
    fn an_entry_that_covers_a_checkbox_wins() {
        let config = config(&["github"]);
        let other = strings(&["memory*", "*"]);
        let picker = ToolPicker::new(
            &config,
            None,
            &set(&["memory_add", "schedule"]),
            &other[..1],
        );
        let state = |name: &str| {
            picker
                .core
                .iter()
                .find(|choice| choice.value == name)
                .unwrap()
                .state
                .clone()
        };
        assert_eq!(state("memory_add"), ToolState::Via("memory*".into()));
        assert_eq!(state("memory_search"), ToolState::Via("memory*".into()));
        assert_eq!(state("schedule"), ToolState::On);
        assert_eq!(state("load_skill"), ToolState::Off);
        assert_eq!(picker.toolsets[0].state, ToolState::Off);

        // `*` covers a toolset as a whole, `github__create_*` doesn't.
        let all = ToolPicker::new(&config, None, &set(&[]), &other[1..]);
        assert_eq!(all.toolsets[0].state, ToolState::Via("*".into()));
        let some = ToolPicker::new(&config, None, &set(&[]), &strings(&["github__create_*"]));
        assert_eq!(some.toolsets[0].state, ToolState::Off);

        assert_eq!(
            compose(
                &config,
                None,
                &set(&["memory_add", "schedule"]),
                &other[..1]
            ),
            ["schedule", "memory*"]
        );
    }

    #[test]
    fn compose_ignores_entries_with_no_checkbox_and_repeats() {
        let config = config(&[]);
        let picked = set(&["memory_edit", "evil__*", "load_skill"]);
        assert_eq!(
            compose(&config, None, &picked, &strings(&["a", "a", "b"])),
            ["load_skill", "memory_edit", "a", "b"]
        );
    }

    /// A configuration with a global `github` and an MCP server `notes` of `ann` and of `bob`, and
    /// `wiki` of `ann`.
    fn config_with_servers() -> Config {
        let mut config = config(&["github"]);
        for (owner, name) in [("ann", "notes"), ("bob", "notes"), ("ann", "wiki")] {
            let owner = UserId::new(owner).unwrap();
            let mut server = config.toolsets.values().next().unwrap().clone();
            server.name = crate::config::InstanceName::new(name).unwrap();
            server.owner = Some(owner.clone());
            config
                .user_toolsets
                .insert((owner, server.name.clone()), server);
        }
        config
    }

    #[test]
    fn a_user_agent_has_a_box_for_each_of_its_owners_servers_and_no_one_elses() {
        let config = config_with_servers();
        let (ann, bob) = (UserId::new("ann").unwrap(), UserId::new("bob").unwrap());
        let values = |owner: Option<&UserId>| -> Vec<String> {
            ToolPicker::new(&config, owner, &set(&[]), &[])
                .own_toolsets
                .into_iter()
                .map(|choice| choice.value)
                .collect()
        };
        assert_eq!(values(Some(&ann)), ["my_notes__*", "my_wiki__*"]);
        assert_eq!(values(Some(&bob)), ["my_notes__*"]);
        assert!(
            values(None).is_empty(),
            "a global agent has no box for a user's server"
        );
        // The global toolsets are the same for everyone.
        let global = ToolPicker::new(&config, Some(&ann), &set(&[]), &[]).toolsets;
        assert_eq!(global.len(), 1);
        assert_eq!(global[0].value, "github__*");
    }

    #[test]
    fn a_users_own_servers_are_ticked_split_and_composed() {
        let config = config_with_servers();
        let ann = UserId::new("ann").unwrap();
        let tools = strings(&["my_notes__*", "my_wiki__read", "my_gone__*", "github__*"]);
        let (picked, other) = split(&config, Some(&ann), &tools);
        assert_eq!(picked, set(&["github__*", "my_notes__*"]));
        assert_eq!(other, ["my_wiki__read", "my_gone__*"]);
        assert_eq!(
            compose(&config, Some(&ann), &picked, &other),
            ["github__*", "my_notes__*", "my_wiki__read", "my_gone__*"]
        );
        let picker = ToolPicker::new(&config, Some(&ann), &picked, &other);
        assert_eq!(picker.own_toolsets[0].state, ToolState::On);
        assert_eq!(picker.own_toolsets[1].state, ToolState::Off);

        // Without the owner the same entries have no box, so they stay in "Other tools".
        let (picked, other) = split(&config, None, &tools);
        assert_eq!(picked, set(&["github__*"]));
        assert_eq!(other, ["my_notes__*", "my_wiki__read", "my_gone__*"]);
    }
}
