use anyhow::Result;
use gpui::SharedString;
use handlebars::Handlebars;
use serde::Serialize;
use std::sync::Arc;

// Dev builds read the checkout's templates at runtime instead of embedding
// them; see the `assets` crate for the rationale.
util::fs_embed! {
    struct Assets,
    crate_relative = "src/templates",
    root_relative = "crates/agent/src/templates",
    include = ["*.hbs"],
}

pub struct Templates(Handlebars<'static>);

impl Templates {
    pub fn new() -> Arc<Self> {
        let mut handlebars = Handlebars::new();
        handlebars.set_strict_mode(true);
        handlebars.register_helper("contains", Box::new(contains));
        handlebars.register_embed_templates::<Assets>().unwrap();
        Arc::new(Self(handlebars))
    }
}

pub trait Template: Sized {
    const TEMPLATE_NAME: &'static str;

    fn render(&self, templates: &Templates) -> Result<String>
    where
        Self: Serialize + Sized,
    {
        Ok(templates.0.render(Self::TEMPLATE_NAME, self)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkhorseModelPrompt {
    pub name: String,
    pub id: String,
    pub provider: String,
    pub model: String,
}

#[derive(Serialize)]
pub struct SystemPromptTemplate<'a> {
    #[serde(flatten)]
    pub project: &'a prompt_store::ProjectContext,
    pub available_tools: Vec<SharedString>,
    pub model_name: Option<String>,
    pub workhorse_model: Option<WorkhorseModelPrompt>,
    pub date: String,
    /// Contents of the user-global `~/.config/zed/AGENTS.md` file (or the
    /// platform equivalent), if present and non-empty.
    pub user_agents_md: Option<SharedString>,
    /// Whether agent-run terminal commands are wrapped in an OS-level
    /// sandbox for this thread. When `true` — and the `terminal` tool is
    /// in `available_tools` — the rendered prompt describes the sandbox's
    /// read/write/network rules and the per-command flags the model can
    /// request to relax them. Otherwise the prompt omits the sandbox
    /// section entirely.
    pub sandboxing: bool,
    /// Whether the host is Linux. The writable-temp story differs by
    /// platform (Linux exposes an ephemeral `tmpfs` over `/tmp`; other
    /// platforms provide a persistent per-thread `$TMPDIR`), so the sandbox
    /// section describes the right one rather than advertising a `$TMPDIR`
    /// that doesn't behave as stated.
    pub is_linux: bool,
    /// Whether the host is Windows.
    pub is_windows: bool,
    /// Whether the project is untrusted, which withholds some or all of the
    /// thread's tools until the user trusts it.
    pub restricted: bool,
    /// Whether the thread is in Plan mode, where the agent researches and
    /// then presents a plan for approval before changing anything.
    pub plan_mode: bool,
    /// The plan on the Architect canvas, if this thread has one.
    ///
    /// Included because `draft_plan` replaces the plan wholesale. A model that
    /// cannot see the current plan redraws it from scratch and silently discards
    /// everything settled since it was drawn — goals argued out in each step's
    /// own chat, rules, recorded results. It also cannot reuse a step's id
    /// without knowing it, and ids are what keep a step's history attached to it.
    pub plan: Option<String>,
    /// The shell terminal commands run in.
    pub shell: String,
}

impl Template for SystemPromptTemplate<'_> {
    const TEMPLATE_NAME: &'static str = "system_prompt.hbs";
}

/// Handlebars helper for checking if an item is in a list
fn contains(
    h: &handlebars::Helper,
    _: &handlebars::Handlebars,
    _: &handlebars::Context,
    _: &mut handlebars::RenderContext,
    out: &mut dyn handlebars::Output,
) -> handlebars::HelperResult {
    let list = h
        .param(0)
        .and_then(|v| v.value().as_array())
        .ok_or_else(|| {
            handlebars::RenderError::new("contains: missing or invalid list parameter")
        })?;
    let query = h.param(1).map(|v| v.value()).ok_or_else(|| {
        handlebars::RenderError::new("contains: missing or invalid query parameter")
    })?;

    if list.contains(query) {
        out.write("true")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn architect_production_instructions_follow_individual_tool_visibility() {
        let project = prompt_store::ProjectContext::default();
        let templates = Templates::new();
        let tools = [
            "inspect_architect_plan",
            "edit_architect_plan",
            "inspect_architect_run",
        ];
        for visible in tools {
            let rendered = SystemPromptTemplate {
                project: &project,
                available_tools: vec![visible.into()],
                model_name: None,
                workhorse_model: None,
                date: "2026-10-01".into(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode: false,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&templates)
            .unwrap();
            for tool in tools {
                assert_eq!(rendered.contains(&format!("`{tool}`")), tool == visible);
            }
            if visible == "edit_architect_plan" {
                assert!(rendered.contains("permission approval, even in Plan mode"));
                assert!(rendered.contains("unsupported checkpoint rebases are refused"));
                assert!(rendered.contains("even a canvas move can invalidate work"));
                assert!(rendered.contains("unknown impact and no apply token"));
                assert!(rendered.contains("recomputes runtime impact after permission"));
                assert!(rendered.contains("flat acyclic graph"));
                assert!(rendered.contains("cannot infer retained conditional verdicts"));
            }
            if visible == "inspect_architect_run" {
                assert!(rendered.contains("wake this conversation automatically"));
            }
        }
    }

    #[test]
    fn architect_coordinator_instructions_follow_tool_visibility() {
        let project = prompt_store::ProjectContext::default();
        let templates = Templates::new();
        for (tools, inspect, control) in [
            (vec!["refine_step".into()], false, false),
            (vec!["inspect_architect_run".into()], true, false),
            (
                vec![
                    "inspect_architect_run".into(),
                    "control_architect_run".into(),
                ],
                true,
                true,
            ),
        ] {
            let rendered = SystemPromptTemplate {
                project: &project,
                available_tools: tools,
                model_name: None,
                workhorse_model: None,
                date: "2026-10-01".into(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode: false,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&templates)
            .unwrap();
            assert_eq!(rendered.contains("## Architect Coordination"), inspect);
            assert_eq!(
                rendered.contains("`control_architect_run` requires Build mode"),
                control
            );
            if control {
                assert!(rendered.contains("clears checkpoints"));
                assert!(rendered.contains("`revise_step`"));
                assert!(rendered.contains("Completed work cannot be revised"));
                assert!(rendered.contains("does not roll back their file changes"));
                assert!(rendered.contains("`models[].configuration`"));
                assert!(rendered.contains("never split display IDs"));
            }
        }
    }

    #[test]
    fn test_system_prompt_template() {
        let project = prompt_store::ProjectContext::default();
        let mut template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(rendered.contains("You are the Praxis coding agent running inside Praxis"));
        assert!(
            !rendered.contains("You are the Zed"),
            "the agent must not introduce itself as Zed's"
        );
        assert!(rendered.contains("Today's Date: 2026-01-01"));
        assert!(rendered.contains("## Fixing Diagnostics"));
        assert!(rendered.contains("test-model"));
        assert!(
            !rendered.contains("The plan on the canvas"),
            "a thread with no plan should not be told about one"
        );
    }

    /// Redrawing a plan replaces it, so a model that cannot see the current one
    /// discards everything settled since it was drawn.
    #[test]
    fn test_system_prompt_shows_the_plan_when_there_is_one() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["draft_plan".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: Some("- schema — \"Define schema\" [locked: settled, do not rewrite]".into()),
            shell: "bash".to_string(),
        };

        let rendered = template.render(&Templates::new()).unwrap();

        assert!(rendered.contains("## The plan on the canvas"));
        assert!(rendered.contains("Define schema"));
        assert!(
            rendered.contains("Reuse a step's id"),
            "ids are what keep a step's history attached to it"
        );
        assert!(
            !rendered.contains("set_step_locks"),
            "a thread without the tool must not be told to use it"
        );
    }

    #[test]
    fn test_system_prompt_says_locks_change_only_when_the_user_asks() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["draft_plan".into(), "set_step_locks".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: Some("- schema — \"Define schema\" [locked: settled, do not rewrite]".into()),
            shell: "bash".to_string(),
        };

        let rendered = template.render(&Templates::new()).unwrap();

        assert!(rendered.contains("use `set_step_locks`"));
        assert!(rendered.contains("never lock or unlock a step on your own initiative"));
    }

    /// The checklist is something the model reaches for on its own, so the
    /// prompt says when, but only to a thread that has the tool.
    #[test]
    fn test_system_prompt_suggests_a_checklist_only_with_the_tool() {
        let project = prompt_store::ProjectContext::default();
        let render = |available_tools: Vec<SharedString>| {
            SystemPromptTemplate {
                project: &project,
                available_tools,
                model_name: Some("test-model".to_string()),
                workhorse_model: None,
                date: "2026-01-01".to_string(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode: false,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .unwrap()
        };

        let with_tool = render(vec!["update_plan".into()]);
        assert!(with_tool.contains("keep a checklist with `update_plan`"));
        assert!(with_tool.contains("review it at the start of every turn"));
        assert!(!with_tool.contains("run_steps"));
        assert!(!render(Vec::new()).contains("update_plan"));
        let parallel = render(vec!["update_plan".into(), "run_steps".into()]);
        assert!(parallel.contains("at the same time with `run_steps`"));
    }

    #[test]
    fn test_system_prompt_explains_plan_mode_only_in_plan_mode() {
        let project = prompt_store::ProjectContext::default();
        let render = |plan_mode| {
            SystemPromptTemplate {
                project: &project,
                available_tools: vec!["read_file".into(), "exit_plan_mode".into()],
                model_name: Some("test-model".to_string()),
                workhorse_model: None,
                date: "2026-01-01".to_string(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .unwrap()
        };

        let planning = render(true);
        assert!(planning.contains("## Plan mode"));
        assert!(planning.contains("call `exit_plan_mode` with the plan"));
        assert!(!render(false).contains("## Plan mode"));
    }

    #[test]
    fn test_system_prompt_explains_restricted_mode() {
        let project = prompt_store::ProjectContext::default();
        let render = |available_tools: Vec<SharedString>, restricted| {
            SystemPromptTemplate {
                project: &project,
                available_tools,
                model_name: Some("test-model".to_string()),
                workhorse_model: None,
                date: "2026-01-01".to_string(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted,
                plan_mode: true,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .unwrap()
        };

        let nothing = render(Vec::new(), true);
        assert!(nothing.contains("## Restricted Mode"));
        assert!(nothing.contains("withholding all of your tools"));
        assert!(nothing.contains("do not need to start a new thread"));
        // Without the tool, Plan mode must not send the model looking for it.
        assert!(!nothing.contains("exit_plan_mode"));

        let safe_tools = render(vec!["read_file".into()], true);
        assert!(safe_tools.contains("withholding the tools that run commands"));

        assert!(!render(vec!["read_file".into()], false).contains("## Restricted Mode"));
    }

    #[test]
    fn test_background_terminal_guidance_requires_wait_tool() {
        let project = prompt_store::ProjectContext::default();
        let render = |available_tools| {
            SystemPromptTemplate {
                project: &project,
                available_tools,
                model_name: None,
                workhorse_model: None,
                date: "2026-01-01".into(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode: false,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .expect("system prompt should render")
        };
        let background = render(vec!["terminal".into()]);
        assert!(background.contains("## Background terminal tasks"));
        assert!(background.contains("When nothing independent remains"));
        assert!(background.contains("Praxis resumes this conversation automatically"));
        assert!(!background.contains("terminal_wait"));
        assert!(!render(vec!["read_file".into()]).contains("## Background terminal tasks"));
    }

    #[test]
    fn test_system_prompt_renders_grep_and_find_path_tools() {
        let project = prompt_store::ProjectContext::default();
        let mut template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();

        for (available_tools, expect_grep, expect_find_path) in [
            (vec![], false, false),
            (vec!["echo".into()], false, false),
            (vec!["grep".into()], true, false),
            (vec!["find_path".into()], false, true),
            (vec!["grep".into(), "find_path".into()], true, true),
        ] {
            template.available_tools = available_tools;
            let rendered = template.render(&templates).unwrap();
            assert_eq!(rendered.contains("`grep`"), expect_grep);
            assert_eq!(rendered.contains("`find_path`"), expect_find_path);
        }
    }

    #[test]
    fn test_system_prompt_renders_user_agents_md_before_project_rules() {
        use prompt_store::{ProjectContext, RulesFileContext, WorktreeContext};
        use util::rel_path::RelPath;

        let worktrees = vec![WorktreeContext {
            root_name: "my-project".to_string(),
            abs_path: std::path::Path::new("/tmp/my-project").into(),
            rules_file: Some(RulesFileContext {
                path_in_worktree: RelPath::from_unix_str("AGENTS.md").unwrap().into(),
                text: "project-specific guidance".to_string(),
                project_entry_id: 1,
            }),
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: Some("always be concise".into()),
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("### Personal `AGENTS.md`"));
        assert!(rendered.contains("always be concise"));
        assert!(rendered.contains("### Project Rules"));
        assert!(rendered.contains("project-specific guidance"));

        let personal_idx = rendered.find("### Personal `AGENTS.md`").unwrap();
        let project_idx = rendered.find("### Project Rules").unwrap();
        assert!(
            personal_idx < project_idx,
            "personal AGENTS.md should render before project rules so project rules can override it"
        );
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_sandboxing_disabled() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_renders_sandbox_section_with_worktrees_when_enabled() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![
            WorktreeContext {
                root_name: "alpha".to_string(),
                abs_path: std::path::Path::new("/tmp/alpha").into(),
                rules_file: None,
            },
            WorktreeContext {
                root_name: "beta".to_string(),
                abs_path: std::path::Path::new("/tmp/beta").into(),
                rules_file: None,
            },
        ];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("`/tmp/alpha`"));
        assert!(rendered.contains("`/tmp/beta`"));
        assert!(rendered.contains("allow_hosts"));
        assert!(rendered.contains("allow_all_hosts: true"));
        assert!(rendered.contains("fs_write_paths"));
        assert!(rendered.contains("allow_fs_write_all: true"));
        assert!(rendered.contains("unsandboxed: true"));
        assert!(rendered.contains("`.git` directories remain protected"));
        assert!(rendered.contains("Git metadata writes are never grantable inside the sandbox"));
        assert!(rendered.contains("request `unsandboxed: true` with a reason"));
        assert!(rendered.contains("git --no-optional-locks status"));
        assert!(rendered.contains("for the rest of the thread"));
        // macOS tolerates granting a not-yet-existing path, so the
        // existing-directory requirement must not be stated there; the
        // `create_directory` flow is the preferred guidance instead.
        assert!(!rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_linux_sandbox_section_omits_tmpdir() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("/tmp/alpha").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: true,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        // On Linux we must not advertise the special persistent `$TMPDIR`.
        assert!(!rendered.contains("$TMPDIR"));
        assert!(rendered.contains("`/tmp` is writable"));
        assert!(rendered.contains("`/tmp/alpha`"));
        // Linux write grants must already exist (bwrap binds existing paths).
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_windows_sandbox_section_rejects_host_specific_network() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("C:/Users/me/project").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: true,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "powershell".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("inside a Windows AppContainer sandbox"));
        assert!(rendered.contains("`.git` directories remain protected"));
        assert!(rendered.contains("Host-scoped network access works through an HTTP/HTTPS proxy"));
        assert!(rendered.contains("allow_all_hosts: true"));
        assert!(rendered.contains("git --no-optional-locks status"));
        // Out-of-project `create_directory` grants aren't supported on Windows,
        // so the prompt must not recommend that flow; it suggests granting the
        // nearest existing parent instead.
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("nearest existing parent directory"));
        assert!(!rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_sandbox_section_handles_zero_worktrees() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("No project directories are currently writable"));
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_terminal_tool_unavailable() {
        // A profile can disable the terminal tool entirely; the prompt must not
        // describe a sandboxed `terminal` tool the model doesn't have.
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_omits_user_agents_md_section_when_absent() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("### Personal `AGENTS.md`"));
    }

    #[test]
    fn test_system_prompt_does_not_render_legacy_zed_rules_section() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            workhorse_model: None,
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            restricted: false,
            plan_mode: false,
            plan: None,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("The user has specified the following rules"));
        assert!(!rendered.contains("Rules title:"));
    }

    #[test]
    fn test_system_prompt_describes_workhorse_delegation_when_configured() {
        let project = prompt_store::ProjectContext::default();
        let templates = Templates::new();
        let render = |tools: Vec<SharedString>, workhorse_model: Option<WorkhorseModelPrompt>| {
            SystemPromptTemplate {
                project: &project,
                available_tools: tools,
                model_name: Some("Gemini 4 Carbon".into()),
                workhorse_model,
                date: "2026-11-18".into(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                restricted: false,
                plan_mode: false,
                plan: None,
                shell: "bash".to_string(),
            }
            .render(&templates)
            .unwrap()
        };

        let without_workhorse = render(vec!["spawn_agent".into()], None);
        assert!(without_workhorse.contains("prefer doing the work directly"));
        assert!(!without_workhorse.contains("faster workhorse model"));

        let with_workhorse = render(
            vec![
                "spawn_agent".into(),
                "run_steps".into(),
                "draft_plan".into(),
            ],
            Some(WorkhorseModelPrompt {
                name: "Gemini 4 Hydrogen".into(),
                id: "google/gemini-4-hydrogen".into(),
                provider: "google".into(),
                model: "gemini-4-hydrogen".into(),
            }),
        );
        assert!(with_workhorse.contains("Gemini 4 Hydrogen"));
        assert!(with_workhorse.contains("`google/gemini-4-hydrogen`"));
        assert!(with_workhorse.contains("proactively offload bulk work to the workhorse model"));
        assert!(with_workhorse.contains("`run_steps`"));
        assert!(
            with_workhorse
                .contains(r#""model": {"provider": "google", "model": "gemini-4-hydrogen"}"#)
        );
        assert!(!with_workhorse.contains("prefer doing the work directly"));
    }
}
