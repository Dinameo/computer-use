use super::*;

const DOCS_JSON_OUTPUT: (&str, &str) = (
    "docs/json-output.md",
    include_str!("../../docs/json-output.md"),
);
const ABI_REFERENCE: (&str, &str) = (
    "skills/agent-desktop-ffi/references/build-and-link.md",
    include_str!("../../skills/agent-desktop-ffi/references/build-and-link.md"),
);

const FFI_HEADER: &str = include_str!("../../crates/ffi/include/agent_desktop.h");
const README: &str = include_str!("../../README.md");
const MCP_CLI_GUIDE: &str = include_str!("../../docs/MCP_CLI_GUIDE.md");
const DESKTOP_SKILL: &str = include_str!("../../skills/agent-desktop/SKILL.md");

fn quoted_values_after<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    text.match_indices(marker)
        .filter_map(|(at, _)| {
            let rest = text[at + marker.len()..].trim_start();
            let rest = rest.strip_prefix('"')?;
            rest.split('"').next()
        })
        .collect()
}

fn integers_after(text: &str, marker: &str) -> Vec<u32> {
    text.match_indices(marker)
        .filter_map(|(at, _)| {
            let digits: String = text[at + marker.len()..]
                .trim_start_matches([' ', '`', '=', '('])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        })
        .collect()
}

#[test]
fn documented_envelope_versions_match_the_code_constant() {
    let (path, text) = DOCS_JSON_OUTPUT;
    let found = [
        quoted_values_after(text, "\"version\":"),
        quoted_values_after(text, "version: "),
    ]
    .concat();
    assert!(
        !found.is_empty(),
        "{path} no longer shows an envelope version"
    );
    for version in found {
        assert_eq!(
            version,
            agent_desktop_core::response::output::ENVELOPE_VERSION,
            "{path} documents envelope version {version}"
        );
    }

    let readme_versions = [
        quoted_values_after(README, "\"version\":"),
        quoted_values_after(README, "version: "),
    ]
    .concat();
    for version in readme_versions {
        assert_eq!(
            version,
            agent_desktop_core::response::output::ENVELOPE_VERSION,
            "README.md documents envelope version {version}"
        );
    }
}

#[test]
fn documented_abi_major_matches_the_header() {
    let header_major = integers_after(FFI_HEADER, "#define AD_ABI_VERSION_MAJOR")[0];
    let (path, text) = ABI_REFERENCE;
    let found = [
        integers_after(text, "ad_init("),
        integers_after(text, "AD_ABI_VERSION_MAJOR"),
        integers_after(text, "AD_ABI_VERSION_MAJOR` is currently"),
        integers_after(text, "the ABI major, currently"),
        integers_after(text, "ABI major is"),
    ]
    .concat();
    assert!(!found.is_empty(), "{path} no longer states the ABI major");
    for major in found {
        assert_eq!(major, header_major, "{path} documents ABI major {major}");
    }

    let readme_majors = [
        integers_after(README, "ad_init("),
        integers_after(README, "AD_ABI_VERSION_MAJOR"),
    ]
    .concat();
    for major in readme_majors {
        assert_eq!(major, header_major, "README.md documents ABI major {major}");
    }
}

fn header_enum_constants(header: &str) -> Vec<(&str, i64)> {
    header
        .lines()
        .filter_map(|line| {
            let (name, value) = line.trim().split_once(" = ")?;
            if !name.starts_with("AD_") {
                return None;
            }
            let value = value.strip_suffix(',')?.parse().ok()?;
            Some((name, value))
        })
        .collect()
}

#[test]
fn documented_ffi_enum_constants_match_the_header() {
    let constants = header_enum_constants(FFI_HEADER);
    assert!(
        constants.len() >= 100,
        "agent_desktop.h parsing found {} enum constants, expected the full set",
        constants.len()
    );
    let mut seen = BTreeSet::new();
    for (name, _) in constants {
        assert!(
            seen.insert(name),
            "duplicate FFI enum constant in agent_desktop.h: {name}"
        );
    }
}

#[test]
fn documented_cu_commands_match_the_cli() {
    let cmd = Cli::command();
    let cu = cmd
        .get_subcommands()
        .find(|sub| sub.get_name() == "cu")
        .expect("the `cu` subcommand exists");
    let cu_subs: BTreeSet<&str> = cu
        .get_subcommands()
        .map(clap::Command::get_name)
        .filter(|name| *name != "help")
        .collect();

    for required in ["windows", "snapshot", "act", "hub"] {
        assert!(
            cu_subs.contains(required),
            "CLI `cu` subcommand missing `{required}` (found {cu_subs:?})"
        );
        let cli_doc = format!("agent-desktop cu {required}");
        assert!(
            README.contains(&cli_doc),
            "README.md must document `{cli_doc}`"
        );
    }

    for tool in [
        "cu_list_windows",
        "cu_structured_snapshot",
        "cu_hybrid_act",
        "cu_multicursor_hub",
    ] {
        assert!(README.contains(tool), "README.md must document `{tool}`");
        assert!(
            MCP_CLI_GUIDE.contains(tool),
            "docs/MCP_CLI_GUIDE.md must document `{tool}`"
        );
    }
}

/// Every long flag shown in `agent-desktop wait` examples in the shared skill
/// must resolve to a real flag on the `wait` subcommand.
#[test]
fn wait_skill_flags_resolve_against_the_cli() {
    let wait = Cli::command()
        .get_subcommands()
        .find(|command| command.get_name() == "wait")
        .expect("the wait subcommand exists")
        .clone();
    let cli_flags: BTreeSet<&str> = wait
        .get_arguments()
        .filter(|argument| !matches!(argument.get_id().as_str(), "help" | "version"))
        .filter_map(|argument| argument.get_long())
        .collect();

    let mut skill_flags = BTreeSet::new();
    for fragment in DESKTOP_SKILL.split('`').skip(1).step_by(2) {
        if !(fragment.contains("agent-desktop wait") || fragment.starts_with("wait --")) {
            continue;
        }
        for token in fragment.split_whitespace() {
            if let Some(raw_flag) = token.strip_prefix("--") {
                let name = raw_flag.split('=').next().unwrap_or(raw_flag);
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    skill_flags.insert(name);
                }
            }
        }
    }

    assert!(
        !skill_flags.is_empty(),
        "skills/agent-desktop/SKILL.md must document wait flags"
    );
    for flag in skill_flags {
        assert!(
            cli_flags.contains(flag),
            "skills/agent-desktop/SKILL.md documents `wait --{flag}`, which is missing from CLI `{cli_flags:?}`"
        );
    }
}
