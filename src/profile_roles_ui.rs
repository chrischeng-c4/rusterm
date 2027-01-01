//! Pure view-state logic for the four agent roles in Profile settings (#518 PR 2).
//!
//! No subprocesses or filesystem calls happen here. All options come strictly
//! from the in-memory [`AgentCatalog`] values: `visible_models()` for choices
//! and `find_model()` to decide whether a saved model name is known.

use crate::agent_catalog::{AgentCatalog, AgentKind};
use crate::agent_signin::CheckOutcome;
use crate::profiles::AuthSource;
use crate::roles::{AgentRole, RoleDefaults};

/// Screen order required by the approved #518 design.
/// `AgentRole::ALL` keeps its own CLI order; do not change it.
pub(crate) const SCREEN_ROLE_ORDER: [AgentRole; 4] = [
    AgentRole::Console,
    AgentRole::Planner,
    AgentRole::Worker,
    AgentRole::Reviewer,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorderTone {
    None,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IssueTone {
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IssueAction {
    SignIn(AgentKind),
    CheckLogin(AgentKind),
    AddApiKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleIssue {
    pub tone: IssueTone,
    pub text: String,
    pub action: Option<IssueAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleRowState {
    pub role: AgentRole,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub agent: Option<AgentKind>,
    pub agent_display: String,
    pub agent_border: BorderTone,
    pub agent_enabled: bool,
    pub model_raw: Option<String>,
    pub model_display: String,
    pub model_border: BorderTone,
    pub model_enabled: bool,
    pub effort_raw: Option<String>,
    pub effort_display: String,
    pub effort_border: BorderTone,
    pub effort_enabled: bool,
    /// Choices offered in the effort dropdown (`None` means `"Default"`).
    pub effort_options: Vec<Option<String>>,
    pub queue_note: Option<&'static str>,
    pub issues: Vec<RoleIssue>,
    pub broken_saved_entry: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogBanner {
    pub text: String,
    pub agents: Vec<AgentKind>,
    pub unavailable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RolesSectionState {
    pub malformed: bool,
    pub malformed_text: Option<&'static str>,
    pub banners: Vec<CatalogBanner>,
    pub rows: Vec<RoleRowState>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CatalogSlots<'a> {
    pub claude: Option<&'a AgentCatalog>,
    pub agy: Option<&'a AgentCatalog>,
    pub codex: Option<&'a AgentCatalog>,
}

impl<'a> CatalogSlots<'a> {
    pub(crate) fn get(&self, agent: AgentKind) -> Option<&'a AgentCatalog> {
        match agent {
            AgentKind::Claude => self.claude,
            AgentKind::Agy => self.agy,
            AgentKind::Codex => self.codex,
        }
    }
}

pub(crate) const fn role_title(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Console => "Console",
        AgentRole::Planner => "Planner",
        AgentRole::Worker => "Worker",
        AgentRole::Reviewer => "Reviewer",
    }
}

pub(crate) const fn role_subtitle(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Console => "Hands out work and answers questions",
        AgentRole::Planner => "Checks if an issue is ready, writes issues and screen designs",
        AgentRole::Worker => "Builds, tests and delivers a PR or MR",
        AgentRole::Reviewer => "Checks the changes of others · can still write files",
    }
}

pub(crate) const fn agent_display_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude Code",
        AgentKind::Agy => "agy",
        AgentKind::Codex => "Codex",
    }
}

/// Formats a model's display name for the UI without modifying the catalog.
/// Capitalizes the first ASCII letter when `display_name == id`.
pub(crate) fn display_model_name(id: &str, display_name: &str) -> String {
    let _ = id;
    display_name.to_owned()
}

/// Computes the full in-memory state of the ROLES section.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_roles_section(
    defaults: &RoleDefaults,
    catalogs: &CatalogSlots<'_>,
    signin: impl Fn(AgentKind) -> CheckOutcome,
    is_custom_profile: bool,
    profile_source: AuthSource,
    key_verified: Option<bool>,
) -> RolesSectionState {
    let _ = (
        defaults,
        catalogs,
        signin,
        is_custom_profile,
        profile_source,
        key_verified,
    );
    RolesSectionState {
        malformed: false,
        malformed_text: None,
        banners: Vec::new(),
        rows: Vec::new(),
    }
}

/// Computes `(agent, model, effort)` to write when the user chooses an agent (Rule 6).
/// Returns `None` when picking the already-chosen valid agent.
pub(crate) fn choose_agent(
    current_agent: Option<AgentKind>,
    current_is_broken: bool,
    new_agent: AgentKind,
    catalog: Option<&AgentCatalog>,
) -> Option<(AgentKind, Option<String>, Option<String>)> {
    let _ = (current_agent, current_is_broken, new_agent, catalog);
    None
}

/// Computes `(model, effort)` to write when the user chooses a model (Rule 7).
pub(crate) fn choose_model(
    current_effort: Option<&str>,
    new_model: &str,
    catalog: Option<&AgentCatalog>,
) -> (String, Option<String>) {
    let _ = (current_effort, catalog);
    (new_model.to_owned(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_catalog::{CatalogSource, ModelEntry};
    use crate::agent_signin::SignInState;
    use serde_json::json;

    fn entry(id: &str, display: &str, efforts: &[&str], default: Option<&str>) -> ModelEntry {
        ModelEntry {
            id: id.to_owned(),
            display_name: display.to_owned(),
            efforts: efforts.iter().map(|s| (*s).to_owned()).collect(),
            default_effort: default.map(str::to_owned),
            hidden: false,
            efforts_known: true,
        }
    }

    fn claude_catalog() -> AgentCatalog {
        AgentCatalog {
            agent: AgentKind::Claude,
            source: CatalogSource::Builtin,
            fetched_at: None,
            fetched_date: None,
            stale: false,
            warnings: Vec::new(),
            program_path: None,
            models: vec![
                entry("fable", "fable", &["low", "medium", "high", "xhigh", "max"], None),
                entry("opus", "opus", &["low", "medium", "high", "xhigh", "max"], None),
                entry("sonnet", "sonnet", &["low", "medium", "high", "xhigh", "max"], None),
                entry("haiku", "haiku", &["low", "medium", "high", "xhigh", "max"], None),
            ],
        }
    }

    fn agy_catalog(stale: bool, date: Option<&str>) -> AgentCatalog {
        AgentCatalog {
            agent: AgentKind::Agy,
            source: CatalogSource::Cache,
            fetched_at: date.map(|_| 1_700_000_000),
            fetched_date: date.map(str::to_owned),
            stale,
            warnings: if stale {
                vec!["offline".into()]
            } else {
                Vec::new()
            },
            program_path: Some("/bin/agy".into()),
            models: vec![
                entry(
                    "gemini-helium",
                    "Gemini Helium",
                    &["low", "medium", "high", "xhigh"],
                    None,
                ),
                ModelEntry {
                    id: "orchestrator-neon".into(),
                    display_name: "Orchestrator (Neon)".into(),
                    efforts: Vec::new(),
                    default_effort: None,
                    hidden: false,
                    efforts_known: true,
                },
                ModelEntry {
                    id: "mystery-model".into(),
                    display_name: "Mystery Model".into(),
                    efforts: Vec::new(),
                    default_effort: None,
                    hidden: false,
                    efforts_known: false,
                },
            ],
        }
    }

    fn codex_catalog(stale: bool, date: Option<&str>) -> AgentCatalog {
        AgentCatalog {
            agent: AgentKind::Codex,
            source: CatalogSource::Cache,
            fetched_at: date.map(|_| 1_700_000_000),
            fetched_date: date.map(str::to_owned),
            stale,
            warnings: if stale {
                vec!["offline".into()]
            } else {
                Vec::new()
            },
            program_path: Some("/bin/codex".into()),
            models: vec![
                entry(
                    "gpt-6.3-astra",
                    "GPT-6.3-Astra",
                    &["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
                    Some("high"),
                ),
                entry(
                    "gpt-6.2-sol",
                    "GPT-6.2-Sol",
                    &["low", "medium", "high", "xhigh", "max", "ultra"],
                    Some("medium"),
                ),
                ModelEntry {
                    id: "hidden-model".into(),
                    display_name: "Hidden".into(),
                    efforts: vec!["low".into()],
                    default_effort: None,
                    hidden: true,
                    efforts_known: true,
                },
            ],
        }
    }

    fn unavailable(agent: AgentKind) -> AgentCatalog {
        AgentCatalog {
            agent,
            source: CatalogSource::Unavailable,
            fetched_at: None,
            fetched_date: None,
            stale: false,
            warnings: vec!["unavailable".into()],
            program_path: None,
            models: Vec::new(),
        }
    }

    fn all_signed_in(_: AgentKind) -> CheckOutcome {
        CheckOutcome::SIGNED_IN
    }

    #[test]
    fn screen_order_is_console_planner_worker_reviewer() {
        assert_eq!(
            SCREEN_ROLE_ORDER,
            [
                AgentRole::Console,
                AgentRole::Planner,
                AgentRole::Worker,
                AgentRole::Reviewer,
            ]
        );
        // AgentRole::ALL stays untouched for CLI and existing tests.
        assert_eq!(
            AgentRole::ALL,
            [
                AgentRole::Console,
                AgentRole::Worker,
                AgentRole::Reviewer,
                AgentRole::Planner,
            ]
        );
        assert!(role_subtitle(AgentRole::Reviewer).contains("can still write files"));
        assert!(!role_subtitle(AgentRole::Planner).contains("can still write files"));
        assert!(!role_subtitle(AgentRole::Console).contains("can still write files"));
        assert!(!role_subtitle(AgentRole::Worker).contains("can still write files"));
    }

    #[test]
    fn capitalizes_display_name_only_when_equal_to_id() {
        assert_eq!(display_model_name("opus", "opus"), "Opus");
        assert_eq!(display_model_name("fable", "fable"), "Fable");
        assert_eq!(
            display_model_name("gemini-helium", "Gemini Helium"),
            "Gemini Helium"
        );
        assert_eq!(
            display_model_name("gpt-6.3-astra", "GPT-6.3-Astra"),
            "GPT-6.3-Astra"
        );
    }

    #[test]
    fn default_roles_listed_models_and_persistent_queue_note() {
        let claude = claude_catalog();
        let agy = agy_catalog(false, Some("2026-12-30"));
        let codex = codex_catalog(false, Some("2026-12-30"));
        let section = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots {
                claude: Some(&claude),
                agy: Some(&agy),
                codex: Some(&codex),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert!(!section.malformed);
        assert!(section.banners.is_empty());
        assert_eq!(section.rows.len(), 4);
        assert_eq!(section.rows[0].title, "Console");
        assert_eq!(section.rows[0].model_display, "Opus");
        assert_eq!(section.rows[0].effort_display, "low");
        assert!(section.rows[0].issues.is_empty());
        assert_eq!(section.rows[1].title, "Planner");
        assert_eq!(section.rows[2].title, "Worker");
        assert_eq!(section.rows[2].model_display, "Gemini Helium");
        assert_eq!(section.rows[3].title, "Reviewer");
        assert_eq!(section.rows[3].model_display, "GPT-6.3-Astra");
        assert_eq!(
            section.rows[3].queue_note,
            Some("persistent: messages wait in the queue")
        );
    }

    #[test]
    fn unlisted_model_warns_and_offers_all_agent_efforts() {
        let claude = claude_catalog();
        let mut roles = RoleDefaults::Empty;
        roles
            .set(
                AgentRole::Worker,
                "claude",
                Some("claude-sonnet-4-9-custom"),
                Some("high"),
            )
            .unwrap();
        let section = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: Some(&claude),
                agy: None,
                codex: None,
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        let worker = &section.rows[2];
        assert_eq!(worker.model_display, "claude-sonnet-4-9-custom");
        assert_eq!(worker.model_border, BorderTone::Warn);
        assert!(worker
            .issues
            .iter()
            .any(|i| i.tone == IssueTone::Warn
                && i.text == "Not in the list of Claude Code. Kept as it is, unverified."));
        assert_eq!(
            worker.effort_options,
            vec![
                Some("low".into()),
                Some("medium".into()),
                Some("high".into()),
                Some("xhigh".into()),
                Some("max".into()),
            ]
        );
    }

    #[test]
    fn hidden_model_is_still_recognized_by_find_model() {
        let codex = codex_catalog(false, Some("2026-12-30"));
        let mut roles = RoleDefaults::Empty;
        roles
            .set(
                AgentRole::Reviewer,
                "codex",
                Some("hidden-model"),
                Some("low"),
            )
            .unwrap();
        let section = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: None,
                codex: Some(&codex),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        let reviewer = &section.rows[3];
        assert_eq!(reviewer.model_border, BorderTone::None);
        assert_eq!(reviewer.effort_border, BorderTone::None);
        assert!(reviewer.issues.is_empty());
    }

    #[test]
    fn unsupported_effort_marks_error_and_hides_queue_note() {
        let codex = codex_catalog(false, Some("2026-12-30"));
        let mut roles = RoleDefaults::Empty;
        roles
            .set(
                AgentRole::Reviewer,
                "codex",
                Some("gpt-6.2-sol"),
                Some("persistent"),
            )
            .unwrap();
        let section = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: None,
                codex: Some(&codex),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        let reviewer = &section.rows[3];
        assert_eq!(reviewer.effort_border, BorderTone::Error);
        assert_eq!(reviewer.queue_note, None);
        assert!(reviewer.issues.iter().any(|i| i.tone == IssueTone::Error
            && i.text == "Kept as it is, but GPT-6.2-Sol has only low, medium, high, xhigh, max, ultra."));
    }

    #[test]
    fn no_efforts_and_unknown_efforts_models() {
        let agy = agy_catalog(false, Some("2026-12-30"));
        let mut roles = RoleDefaults::Empty;
        roles
            .set(AgentRole::Worker, "agy", Some("orchestrator-neon"), None)
            .unwrap();
        roles
            .set(AgentRole::Planner, "agy", Some("mystery-model"), None)
            .unwrap();
        let section = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy),
                codex: None,
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(section.rows[2].effort_display, "Default");
        assert!(!section.rows[2].effort_enabled);
        assert_eq!(section.rows[1].effort_display, "Default");
        assert!(!section.rows[1].effort_enabled);

        // Saved effort on no-efforts model: kept, error border, can pick Default.
        roles
            .set(
                AgentRole::Worker,
                "agy",
                Some("orchestrator-neon"),
                Some("high"),
            )
            .unwrap();
        // Saved effort on unknown-efforts model: kept, warn border (not error), can pick Default.
        roles
            .set(
                AgentRole::Planner,
                "agy",
                Some("mystery-model"),
                Some("high"),
            )
            .unwrap();
        let section = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy),
                codex: None,
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        let worker = &section.rows[2];
        assert_eq!(worker.effort_display, "high");
        assert!(worker.effort_enabled);
        assert_eq!(worker.effort_border, BorderTone::Error);
        assert_eq!(worker.effort_options, vec![None]);

        let planner = &section.rows[1];
        assert_eq!(planner.effort_display, "high");
        assert!(planner.effort_enabled);
        assert_eq!(planner.effort_border, BorderTone::Warn);
        assert_eq!(planner.effort_options, vec![None]);
    }

    #[test]
    fn stale_offline_and_unavailable_banners_and_no_combo_error() {
        let agy_old = agy_catalog(true, Some("2026-12-20"));
        let codex_old = codex_catalog(true, Some("2026-12-28"));
        let mut roles = RoleDefaults::Empty;
        roles
            .set(
                AgentRole::Reviewer,
                "codex",
                Some("gpt-6.2-sol"),
                Some("persistent"),
            )
            .unwrap();

        // Two different dates.
        let s = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy_old),
                codex: Some(&codex_old),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(s.banners.len(), 1);
        assert!(s.banners[0].text.contains("2026-12-20"));
        assert!(s.banners[0].text.contains("2026-12-28"));
        // Stale list never marks combo wrong!
        assert_ne!(s.rows[3].effort_border, BorderTone::Error);

        // Same date.
        let agy_same = agy_catalog(true, Some("2026-12-28"));
        let s = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy_same),
                codex: Some(&codex_old),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(
            s.banners[0].text,
            "Offline. Model lists of agy and Codex are from 2026-12-28."
        );

        // One offline.
        let s = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy_same),
                codex: None,
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(
            s.banners[0].text,
            "Offline. Model list of agy is from 2026-12-28."
        );

        // Skips agent whose program is not found.
        let s = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: Some(&agy_same),
                codex: Some(&unavailable(AgentKind::Codex)),
            },
            |a| match a {
                AgentKind::Agy | AgentKind::Codex => CheckOutcome::MISSING_CLI,
                AgentKind::Claude => CheckOutcome::SIGNED_IN,
            },
            false,
            AuthSource::Native,
            None,
        );
        assert!(s.banners.is_empty());

        // No list at all for Codex (installed).
        let s = build_roles_section(
            &roles,
            &CatalogSlots {
                claude: None,
                agy: None,
                codex: Some(&unavailable(AgentKind::Codex)),
            },
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(
            s.banners[0].text,
            "No model list of Codex. Names are unverified."
        );
        assert!(s.banners[0].unavailable);
        assert_eq!(s.rows[3].model_border, BorderTone::None);
    }

    #[test]
    fn loading_shows_saved_names_without_marks() {
        let s = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots::default(),
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert!(s.banners.is_empty());
        assert_eq!(s.rows[2].model_display, "gemini-helium");
        assert_eq!(s.rows[2].model_border, BorderTone::None);
        assert_eq!(s.rows[2].effort_border, BorderTone::None);
        assert!(s.rows[2].issues.is_empty());
    }

    #[test]
    fn broken_role_and_malformed_roles_object() {
        let map = serde_json::from_value::<RoleDefaults>(json!({
            "worker": { "agent": "bogus", "model": "x" },
            "planner": 42
        }))
        .unwrap();
        let s = build_roles_section(
            &map,
            &CatalogSlots::default(),
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        let worker = &s.rows[2];
        assert!(worker.broken_saved_entry);
        assert_eq!(worker.agent_display, "bogus");
        assert_eq!(worker.agent_border, BorderTone::Error);
        assert!(worker.agent_enabled);
        assert!(!worker.model_enabled);
        assert!(!worker.effort_enabled);
        assert!(worker
            .issues
            .iter()
            .any(|i| i.text == "Kept as it is. Choose an agent to replace it."));

        let planner = &s.rows[1];
        assert!(planner.broken_saved_entry);
        assert_eq!(planner.agent_border, BorderTone::Error);
        assert!(!planner.model_enabled);
        assert!(!planner.effort_enabled);

        let malformed = RoleDefaults::Malformed(json!("oops"));
        let s = build_roles_section(
            &malformed,
            &CatalogSlots::default(),
            all_signed_in,
            false,
            AuthSource::Native,
            None,
        );
        assert!(s.malformed);
        assert_eq!(
            s.malformed_text,
            Some("The saved roles cannot be read. Kept as they are.")
        );
        for row in &s.rows {
            assert!(!row.agent_enabled);
            assert!(!row.model_enabled);
            assert!(!row.effort_enabled);
        }
    }

    #[test]
    fn choose_agent_and_choose_model_rules() {
        let claude = claude_catalog();
        let agy = agy_catalog(false, None);
        let codex = codex_catalog(false, None);

        // Same valid agent: no write.
        assert_eq!(
            choose_agent(Some(AgentKind::Claude), false, AgentKind::Claude, Some(&claude)),
            None
        );
        // Same agent on broken entry: repairs it!
        assert_eq!(
            choose_agent(Some(AgentKind::Claude), true, AgentKind::Claude, Some(&claude)),
            Some((AgentKind::Claude, Some("fable".into()), Some("high".into())))
        );
        // New agent with high effort available.
        assert_eq!(
            choose_agent(Some(AgentKind::Claude), false, AgentKind::Codex, Some(&codex)),
            Some((
                AgentKind::Codex,
                Some("gpt-6.3-astra".into()),
                Some("high".into())
            ))
        );
        // First visible model without `high` falls back to `default_effort`.
        let mut codex_no_high = codex.clone();
        codex_no_high.models[0].efforts = vec!["low".into(), "medium".into()];
        codex_no_high.models[0].default_effort = Some("medium".into());
        assert_eq!(
            choose_agent(
                Some(AgentKind::Claude),
                false,
                AgentKind::Codex,
                Some(&codex_no_high)
            ),
            Some((
                AgentKind::Codex,
                Some("gpt-6.3-astra".into()),
                Some("medium".into())
            ))
        );
        // First visible model with no efforts saves None effort.
        let mut agy_no_eff = agy.clone();
        agy_no_eff.models.remove(0);
        assert_eq!(
            choose_agent(
                Some(AgentKind::Claude),
                false,
                AgentKind::Agy,
                Some(&agy_no_eff)
            ),
            Some((AgentKind::Agy, Some("orchestrator-neon".into()), None))
        );
        // No list at all: only agent saved.
        assert_eq!(
            choose_agent(Some(AgentKind::Claude), false, AgentKind::Codex, None),
            Some((AgentKind::Codex, None, None))
        );

        // choose_model keeps effort even if unsupported.
        assert_eq!(
            choose_model(Some("persistent"), "gpt-6.2-sol", Some(&codex)),
            ("gpt-6.2-sol".into(), Some("persistent".into()))
        );
        // choose_model clears effort on no-efforts and unknown-efforts models.
        assert_eq!(
            choose_model(Some("high"), "orchestrator-neon", Some(&agy)),
            ("orchestrator-neon".into(), None)
        );
        assert_eq!(
            choose_model(Some("high"), "mystery-model", Some(&agy)),
            ("mystery-model".into(), None)
        );
    }

    #[test]
    fn signin_states_and_claude_api_key_rule() {
        let claude = claude_catalog();
        // SignedOut, MissingCli, NotKnown, Checking.
        let s = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots {
                claude: Some(&claude),
                agy: None,
                codex: None,
            },
            |a| match a {
                AgentKind::Claude => CheckOutcome::SIGNED_OUT,
                AgentKind::Agy => CheckOutcome::NOT_KNOWN,
                AgentKind::Codex => CheckOutcome::MISSING_CLI,
            },
            false,
            AuthSource::Native,
            None,
        );
        assert_eq!(s.rows[0].agent_border, BorderTone::Warn);
        assert_eq!(s.rows[0].issues[0].text, "Claude Code: not signed in");
        assert_eq!(
            s.rows[0].issues[0].action,
            Some(IssueAction::SignIn(AgentKind::Claude))
        );
        assert_eq!(s.rows[2].agent_border, BorderTone::Warn);
        assert_eq!(s.rows[2].issues[0].text, "agy: sign-in not known");
        assert_eq!(
            s.rows[2].issues[0].action,
            Some(IssueAction::CheckLogin(AgentKind::Agy))
        );
        assert_eq!(s.rows[3].agent_border, BorderTone::Error);
        assert_eq!(s.rows[3].issues[0].text, "Codex: program not found");
        assert_eq!(
            s.rows[3].issues[0].action,
            Some(IssueAction::CheckLogin(AgentKind::Codex))
        );

        // SignedOut on agy/codex includes "on this Mac".
        let s = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots::default(),
            |a| match a {
                AgentKind::Claude => CheckOutcome {
                    state: SignInState::Checking,
                    reason: None,
                },
                _ => CheckOutcome::SIGNED_OUT,
            },
            false,
            AuthSource::Native,
            None,
        );
        assert!(s.rows[0].issues.is_empty());
        assert_eq!(s.rows[2].issues[0].text, "agy: not signed in on this Mac");
        assert_eq!(
            s.rows[3].issues[0].text,
            "Codex: not signed in on this Mac"
        );

        // Custom profile using API key: verified or unchecked => no warning.
        for key in [Some(true), None] {
            let s = build_roles_section(
                &RoleDefaults::Empty,
                &CatalogSlots {
                    claude: Some(&claude),
                    agy: None,
                    codex: None,
                },
                |_| CheckOutcome::SIGNED_OUT,
                true,
                AuthSource::ApiKey,
                key,
            );
            assert!(s.rows[0].issues.is_empty(), "key={key:?}");
            assert_eq!(s.rows[0].agent_border, BorderTone::None);
        }

        // Custom profile using API key: known missing/wrong => warning with AddApiKey action.
        let s = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots {
                claude: Some(&claude),
                agy: None,
                codex: None,
            },
            |_| CheckOutcome::SIGNED_OUT,
            true,
            AuthSource::ApiKey,
            Some(false),
        );
        assert_eq!(s.rows[0].agent_border, BorderTone::Warn);
        assert_eq!(
            s.rows[0].issues[0].action,
            Some(IssueAction::AddApiKey)
        );

        // Missing CLI is always shown even when API key is verified.
        let s = build_roles_section(
            &RoleDefaults::Empty,
            &CatalogSlots {
                claude: Some(&claude),
                agy: None,
                codex: None,
            },
            |_| CheckOutcome::MISSING_CLI,
            true,
            AuthSource::ApiKey,
            Some(true),
        );
        assert_eq!(s.rows[0].agent_border, BorderTone::Error);
        assert_eq!(
            s.rows[0].issues[0].action,
            Some(IssueAction::CheckLogin(AgentKind::Claude))
        );
    }
}
