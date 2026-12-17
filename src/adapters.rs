use std::path::Path;

use crate::campaign::{AgentKind, Campaign};
use crate::frontmatter::Scalar;
use crate::verb::Verb;

fn kind_flags_argv(campaign: &Campaign) -> Vec<String> {
    let mut argv = Vec::new();
    for (key, value) in &campaign.kind_flags {
        let flag = format!("--{key}");
        match value {
            Scalar::Bool(true) => argv.push(flag),
            Scalar::Bool(false) => continue,
            Scalar::Str(s) => {
                argv.push(flag);
                argv.push(s.clone());
            }
        }
    }
    argv
}

pub fn claude_argv(
    campaign: &Campaign,
    verb: Verb,
    conversation_id: &str,
    prompt_file: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec!["claude".to_string()];
    match verb {
        Verb::Resume => {
            argv.push("--resume".to_string());
            argv.push(conversation_id.to_string());
        }
        Verb::Fresh => {
            argv.push("--session-id".to_string());
            argv.push(conversation_id.to_string());
        }
    }
    argv.push("--name".to_string());
    argv.push(campaign.address.clone());
    if let Some(pf) = prompt_file {
        argv.push("--append-system-prompt-file".to_string());
        argv.push(pf.display().to_string());
    }
    for d in &campaign.add_dirs {
        argv.push("--add-dir".to_string());
        argv.push(d.display().to_string());
    }
    argv.extend(kind_flags_argv(campaign));
    argv
}

// opencode accepts `--session <id>` to continue a session or create it when
// absent, and requires the id to start with `ses`. The recorded conversation
// id is a uuid, so the same id derives the same opencode session on every
// launch and the session log needs nothing opencode-specific.
pub fn opencode_session_id(conversation_id: &str) -> String {
    if conversation_id.starts_with("ses_") {
        return conversation_id.to_string();
    }
    let hex: String = conversation_id.chars().filter(|c| *c != '-').collect();
    format!("ses_{hex}")
}

// opencode has no system-prompt-file flag, so a fresh session is opened with
// a one-line `--prompt` that points the model at the composed prompt file. A
// resumed session already holds that instruction and is not told again.
fn opencode_context_prompt(prompt_file: &Path) -> String {
    format!(
        "Read {} before anything else; it is this session's context.",
        prompt_file.display()
    )
}

// Owner header, effort, MCP servers and extra directories come from the
// project's opencode.json, so only the session, the context prompt and
// explicit kind flags go here.
pub fn opencode_argv(
    campaign: &Campaign,
    verb: Verb,
    conversation_id: &str,
    prompt_file: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        "opencode".to_string(),
        "--session".to_string(),
        opencode_session_id(conversation_id),
    ];
    if let (Verb::Fresh, Some(pf)) = (verb, prompt_file) {
        argv.push("--prompt".to_string());
        argv.push(opencode_context_prompt(pf));
    }
    argv.extend(kind_flags_argv(campaign));
    argv
}

// pi opens the current directory's session with the given id and creates it
// when absent, so fresh and resume differ only in the id. The recorded
// conversation id is a uuid, which pi accepts as is. --approve always trusts
// the project's local extensions. --append-system-prompt takes a file path
// and appends its contents, on every launch, as claude's flag does. pi has no
// extra-directory flag.
pub fn pi_argv(
    campaign: &Campaign,
    conversation_id: &str,
    prompt_file: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        "pi".to_string(),
        "--approve".to_string(),
        "--session-id".to_string(),
        conversation_id.to_string(),
        "--name".to_string(),
        campaign.address.clone(),
    ];
    if let Some(pf) = prompt_file {
        argv.push("--append-system-prompt".to_string());
        argv.push(pf.display().to_string());
    }
    argv.extend(kind_flags_argv(campaign));
    argv
}

pub fn build_argv(
    campaign: &Campaign,
    verb: Verb,
    conversation_id: &str,
    prompt_file: Option<&Path>,
) -> Vec<String> {
    match &campaign.kind {
        AgentKind::Claude => claude_argv(campaign, verb, conversation_id, prompt_file),
        AgentKind::Opencode => opencode_argv(campaign, verb, conversation_id, prompt_file),
        AgentKind::Pi => pi_argv(campaign, conversation_id, prompt_file),
        AgentKind::Other(name) => {
            eprintln!(
                "herdr-estate: no adapter for agent kind '{name}', starting with no mapped flags"
            );
            vec![name.clone()]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn campaign() -> Campaign {
        Campaign {
            address: "home/garden".to_string(),
            estate: "home".to_string(),
            name: "garden".to_string(),
            dir: PathBuf::from("/tmp/garden"),
            workdir: PathBuf::from("/tmp/home"),
            kind: AgentKind::Claude,
            add_dirs: Vec::new(),
            missing_add_dirs: Vec::new(),
            prompt_files: Vec::new(),
            kind_flags: BTreeMap::new(),
            env: BTreeMap::new(),
            prepare: None,
            missing_contract: Vec::new(),
        }
    }

    #[test]
    fn resume_uses_resume_flag() {
        let argv = claude_argv(&campaign(), Verb::Resume, "SID", None);
        let i = argv.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(argv[i + 1], "SID");
        assert!(!argv.contains(&"--session-id".to_string()));
    }

    #[test]
    fn fresh_uses_session_id_flag() {
        let argv = claude_argv(&campaign(), Verb::Fresh, "NEWSID", None);
        let i = argv.iter().position(|a| a == "--session-id").unwrap();
        assert_eq!(argv[i + 1], "NEWSID");
        assert!(!argv.contains(&"--resume".to_string()));
    }

    #[test]
    fn name_is_address() {
        let mut c = campaign();
        c.address = "home/taxes".to_string();
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        let i = argv.iter().position(|a| a == "--name").unwrap();
        assert_eq!(argv[i + 1], "home/taxes");
    }

    #[test]
    fn add_dir_per_path() {
        let mut c = campaign();
        c.add_dirs = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        assert_eq!(argv.iter().filter(|a| *a == "--add-dir").count(), 2);
        assert!(argv.contains(&"/a".to_string()));
        assert!(argv.contains(&"/b".to_string()));
    }

    #[test]
    fn prompt_file_appended() {
        let argv = claude_argv(
            &campaign(),
            Verb::Fresh,
            "S",
            Some(Path::new("/tmp/x.prompt.md")),
        );
        let i = argv
            .iter()
            .position(|a| a == "--append-system-prompt-file")
            .unwrap();
        assert_eq!(argv[i + 1], "/tmp/x.prompt.md");
    }

    #[test]
    fn no_prompt_file_omitted() {
        let argv = claude_argv(&campaign(), Verb::Fresh, "S", None);
        assert!(!argv.contains(&"--append-system-prompt-file".to_string()));
    }

    #[test]
    fn kind_flag_true_is_bare_flag() {
        let mut c = campaign();
        c.kind_flags
            .insert("remote-control".to_string(), Scalar::Bool(true));
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        assert!(argv.contains(&"--remote-control".to_string()));
    }

    #[test]
    fn kind_flag_value_takes_argument() {
        let mut c = campaign();
        c.kind_flags.insert(
            "mcp-config".to_string(),
            Scalar::Str(".mcp.json".to_string()),
        );
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        let i = argv.iter().position(|a| a == "--mcp-config").unwrap();
        assert_eq!(argv[i + 1], ".mcp.json");
    }

    #[test]
    fn kind_flag_false_is_omitted() {
        let mut c = campaign();
        c.kind_flags
            .insert("remote-control".to_string(), Scalar::Bool(false));
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        assert!(!argv.contains(&"--remote-control".to_string()));
    }

    #[test]
    fn no_adapter_warns_and_returns_bare_kind() {
        let mut c = campaign();
        c.kind = AgentKind::Other("codex".to_string());
        let argv = build_argv(&c, Verb::Fresh, "S", None);
        assert_eq!(argv, ["codex"]);
    }

    #[test]
    fn claude_kind_uses_claude_adapter() {
        let c = campaign();
        let argv = build_argv(&c, Verb::Resume, "S", None);
        assert_eq!(argv[0], "claude");
    }

    fn claude_representative() -> Campaign {
        let mut c = campaign();
        c.add_dirs = vec![PathBuf::from("/a")];
        c.kind_flags
            .insert("remote-control".to_string(), Scalar::Bool(true));
        c.kind_flags.insert(
            "mcp-config".to_string(),
            Scalar::Str(".mcp.json".to_string()),
        );
        c
    }

    #[test]
    fn claude_resume_argv_is_exact_through_build_argv() {
        let argv = build_argv(
            &claude_representative(),
            Verb::Resume,
            "3f9c2b7e-11aa-42bb-9cde-0123456789ab",
            Some(Path::new("/tmp/p.md")),
        );
        assert_eq!(
            argv,
            [
                "claude",
                "--resume",
                "3f9c2b7e-11aa-42bb-9cde-0123456789ab",
                "--name",
                "home/garden",
                "--append-system-prompt-file",
                "/tmp/p.md",
                "--add-dir",
                "/a",
                "--mcp-config",
                ".mcp.json",
                "--remote-control",
            ]
        );
    }

    #[test]
    fn claude_fresh_argv_is_exact_through_build_argv() {
        let argv = build_argv(
            &claude_representative(),
            Verb::Fresh,
            "3f9c2b7e-11aa-42bb-9cde-0123456789ab",
            Some(Path::new("/tmp/p.md")),
        );
        assert_eq!(
            argv,
            [
                "claude",
                "--session-id",
                "3f9c2b7e-11aa-42bb-9cde-0123456789ab",
                "--name",
                "home/garden",
                "--append-system-prompt-file",
                "/tmp/p.md",
                "--add-dir",
                "/a",
                "--mcp-config",
                ".mcp.json",
                "--remote-control",
            ]
        );
    }

    fn opencode_campaign() -> Campaign {
        let mut c = claude_representative();
        c.kind = AgentKind::Opencode;
        c.kind_flags.clear();
        c
    }

    #[test]
    fn opencode_fresh_points_the_model_at_the_prompt_file() {
        let id = "3f9c2b7e-11aa-42bb-9cde-0123456789ab";
        let argv = build_argv(
            &opencode_campaign(),
            Verb::Fresh,
            id,
            Some(Path::new("/tmp/p.md")),
        );
        assert_eq!(
            argv,
            [
                "opencode",
                "--session",
                "ses_3f9c2b7e11aa42bb9cde0123456789ab",
                "--prompt",
                "Read /tmp/p.md before anything else; it is this session's context.",
            ]
        );
    }

    #[test]
    fn opencode_resume_names_the_same_session_and_sends_no_prompt() {
        let id = "3f9c2b7e-11aa-42bb-9cde-0123456789ab";
        let resume = build_argv(
            &opencode_campaign(),
            Verb::Resume,
            id,
            Some(Path::new("/tmp/p.md")),
        );
        assert_eq!(
            resume,
            [
                "opencode",
                "--session",
                "ses_3f9c2b7e11aa42bb9cde0123456789ab"
            ]
        );
    }

    #[test]
    fn opencode_fresh_without_a_prompt_file_sends_no_prompt() {
        let argv = build_argv(&opencode_campaign(), Verb::Fresh, "x", None);
        assert_eq!(argv, ["opencode", "--session", "ses_x"]);
    }

    #[test]
    fn opencode_takes_no_claude_only_flags() {
        let argv = build_argv(
            &opencode_campaign(),
            Verb::Fresh,
            "3f9c2b7e-11aa-42bb-9cde-0123456789ab",
            Some(Path::new("/tmp/p.md")),
        );
        for flag in [
            "--name",
            "--add-dir",
            "--append-system-prompt-file",
            "--resume",
        ] {
            assert!(!argv.contains(&flag.to_string()), "{flag}");
        }
    }

    #[test]
    fn opencode_passes_explicit_kind_flags() {
        let mut c = opencode_campaign();
        c.kind_flags.insert("auto".to_string(), Scalar::Bool(true));
        let argv = build_argv(&c, Verb::Resume, "x", None);
        assert_eq!(argv, ["opencode", "--session", "ses_x", "--auto"]);
    }

    #[test]
    fn opencode_session_id_keeps_an_id_already_prefixed() {
        assert_eq!(opencode_session_id("ses_abc"), "ses_abc");
    }

    #[test]
    fn every_argv_component_survives_together() {
        let mut c = campaign();
        c.address = "home/garden".to_string();
        c.add_dirs = vec![
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            PathBuf::from("/c"),
        ];
        c.kind_flags
            .insert("remote-control".to_string(), Scalar::Bool(true));
        c.kind_flags.insert(
            "mcp-config".to_string(),
            Scalar::Str(".mcp.json".to_string()),
        );
        let argv = claude_argv(&c, Verb::Resume, "SID", Some(Path::new("/tmp/p.md")));
        assert_eq!(
            argv,
            vec![
                "claude",
                "--resume",
                "SID",
                "--name",
                "home/garden",
                "--append-system-prompt-file",
                "/tmp/p.md",
                "--add-dir",
                "/a",
                "--add-dir",
                "/b",
                "--add-dir",
                "/c",
                "--mcp-config",
                ".mcp.json",
                "--remote-control",
            ]
        );
    }

    #[test]
    fn a_false_flag_does_not_truncate_flags_that_sort_after_it() {
        let mut c = campaign();
        c.kind_flags.insert("aaa".to_string(), Scalar::Bool(true));
        c.kind_flags.insert("bbb".to_string(), Scalar::Bool(false));
        c.kind_flags
            .insert("ccc".to_string(), Scalar::Str("val".to_string()));
        let argv = claude_argv(&c, Verb::Fresh, "S", None);
        assert!(argv.contains(&"--aaa".to_string()));
        assert!(!argv.contains(&"--bbb".to_string()));
        let i = argv.iter().position(|a| a == "--ccc").unwrap();
        assert_eq!(argv[i + 1], "val");
    }

    fn pi_campaign() -> Campaign {
        let mut c = campaign();
        c.kind = AgentKind::Pi;
        c.add_dirs = vec![PathBuf::from("/a")];
        c
    }

    #[test]
    fn pi_fresh_and_resume_open_the_same_session_with_approve_and_the_prompt_file() {
        let id = "3f9c2b7e-11aa-42bb-9cde-0123456789ab";
        let expected = [
            "pi",
            "--approve",
            "--session-id",
            id,
            "--name",
            "home/garden",
            "--append-system-prompt",
            "/tmp/p.md",
        ];
        for verb in [Verb::Fresh, Verb::Resume] {
            let argv = build_argv(&pi_campaign(), verb, id, Some(Path::new("/tmp/p.md")));
            assert_eq!(argv, expected);
        }
    }

    #[test]
    fn pi_without_a_prompt_file_omits_the_flag() {
        let argv = build_argv(&pi_campaign(), Verb::Fresh, "x", None);
        assert_eq!(
            argv,
            [
                "pi",
                "--approve",
                "--session-id",
                "x",
                "--name",
                "home/garden"
            ]
        );
    }

    #[test]
    fn pi_passes_explicit_kind_flags_after_the_fixed_ones() {
        let mut c = pi_campaign();
        c.kind_flags
            .insert("thinking".to_string(), Scalar::Str("high".to_string()));
        c.kind_flags
            .insert("offline".to_string(), Scalar::Bool(true));
        let argv = build_argv(&c, Verb::Resume, "x", None);
        assert_eq!(argv[argv.len() - 3..], ["--offline", "--thinking", "high"]);
    }
}
