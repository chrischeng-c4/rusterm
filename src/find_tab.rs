//! Pure tab lookup by number, id, whole name, short name, or folder (#561 step 2a).
//!
//! Canonical specification: `docs/pane-names.md` ("Finding a pane by its name").

use std::fmt;

use crate::{tab_id, unique_names};

/// One searchable tab inside a single profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate<'a> {
    pub ws_idx: usize,
    pub tab_idx: usize,
    pub session_id: Option<u64>,
    pub tab_id: &'a str,
    pub workspace: &'a str,
    /// Trimmed explicit `session_name`, or `None` when unnamed.
    pub session_name: Option<&'a str>,
    /// Folder name (`tab.name()`).
    pub folder: &'a str,
}

impl<'a> Candidate<'a> {
    fn display_name(&self) -> &'a str {
        self.session_name.unwrap_or(self.folder)
    }

    fn info(&self) -> MatchInfo {
        MatchInfo {
            ws_idx: self.ws_idx,
            tab_idx: self.tab_idx,
            session_id: self.session_id,
            tab_id: self.tab_id.to_owned(),
            workspace: self.workspace.to_owned(),
            display_name: self.display_name().to_owned(),
        }
    }
}

/// Information about a matched or hinted tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MatchInfo {
    pub ws_idx: usize,
    pub tab_idx: usize,
    pub session_id: Option<u64>,
    pub tab_id: String,
    pub workspace: String,
    pub display_name: String,
}

impl MatchInfo {
    /// Formats as `<workspace>:<name> (#<session_id>)` (or `(<tab_id>)` when
    /// not started), avoiding duplicating `<workspace>:` when the display name
    /// already starts with it.
    pub(crate) fn label(&self) -> String {
        let already_prefixed = self.display_name.split_once(':').is_some_and(|(p, _)| {
            unique_names::compare_key(p) == unique_names::compare_key(&self.workspace)
        });
        let name = if already_prefixed {
            self.display_name.clone()
        } else {
            format!("{}:{}", self.workspace, self.display_name)
        };
        match self.session_id {
            Some(id) => format!("{name} (#{id})"),
            None => format!("{name} ({})", self.tab_id),
        }
    }
}

/// Failure from [`find`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FindError {
    SessionNotFound(u64),
    TabIdNotFound(String),
    Ambiguous {
        target: String,
        matches: Vec<MatchInfo>,
    },
    NotFound {
        target: String,
        caller_ws: Option<String>,
        other_workspaces: Vec<MatchInfo>,
    },
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionNotFound(id) => write!(f, "session {id} not found"),
            Self::TabIdNotFound(id) => write!(f, "no tab with id {id}"),
            Self::Ambiguous { target, matches } => {
                let list: Vec<String> = matches.iter().map(MatchInfo::label).collect();
                write!(
                    f,
                    "ambiguous_target: '{target}' matched {}",
                    list.join(", ")
                )
            }
            Self::NotFound {
                target,
                caller_ws,
                other_workspaces,
            } => {
                if let (Some(ws), false) = (caller_ws.as_deref(), other_workspaces.is_empty()) {
                    let list: Vec<String> = other_workspaces.iter().map(MatchInfo::label).collect();
                    write!(
                        f,
                        "target '{target}' not found in workspace '{ws}'; found in other workspaces: {}",
                        list.join(", ")
                    )
                } else {
                    write!(f, "target '{target}' not found")
                }
            }
        }
    }
}

/// Resolves a single step where exact matches beat case/invisible-folded ones.
fn pick_in_step(
    target: &str,
    exact: Vec<&Candidate<'_>>,
    folded: Vec<&Candidate<'_>>,
) -> Option<Result<MatchInfo, FindError>> {
    let chosen = if !exact.is_empty() {
        exact
    } else if !folded.is_empty() {
        folded
    } else {
        return None;
    };
    if chosen.len() == 1 {
        Some(Ok(chosen[0].info()))
    } else {
        Some(Err(FindError::Ambiguous {
            target: target.to_owned(),
            matches: chosen.into_iter().map(Candidate::info).collect(),
        }))
    }
}

/// Finds a tab among `candidates` following the 5-step rule:
/// 1. Numeric session ID.
/// 2. Tab UUID.
/// 3. Whole `session_name`, in any workspace of the profile.
/// 4. Short name in `caller_ws` (`<workspace>:<name>` or `<name>`), or unique
///    short name across workspaces when `caller_ws` is `None`.
/// 5. Folder: `<folder>` in `caller_ws` (or across workspaces when `None`),
///    or `<workspace>:<folder>` in the named workspace.
///
/// Within each step, letter case and invisible characters are ignored, and an
/// exact match wins over a folded match.
pub(crate) fn find(
    candidates: &[Candidate<'_>],
    target: &str,
    caller_ws: Option<&str>,
) -> Result<MatchInfo, FindError> {
    let target = target.trim();

    // 1. Tab number (never falls through).
    if let Ok(num) = target.parse::<u64>() {
        return candidates
            .iter()
            .find(|c| c.session_id == Some(num))
            .map(Candidate::info)
            .ok_or(FindError::SessionNotFound(num));
    }

    // 2. Tab UUID (never falls through).
    if let Some(uuid) = tab_id::normalized(target) {
        return candidates
            .iter()
            .find(|c| c.tab_id == uuid)
            .map(Candidate::info)
            .ok_or(FindError::TabIdNotFound(uuid));
    }

    let target_key = unique_names::compare_key(target);
    let caller_key = caller_ws.map(unique_names::compare_key);

    // 3. Whole `session_name` in any workspace of this profile.
    {
        let mut exact = Vec::new();
        let mut folded = Vec::new();
        for c in candidates {
            let Some(sn) = c.session_name else { continue };
            if sn == target {
                exact.push(c);
            } else if unique_names::compare_key(sn) == target_key {
                folded.push(c);
            }
        }
        if let Some(res) = pick_in_step(target, exact, folded) {
            return res;
        }
    }

    // 4. Short name in caller's workspace (or across all workspaces when called
    //    from outside with no caller workspace).
    {
        let mut exact = Vec::new();
        let mut folded = Vec::new();
        for c in candidates {
            let Some(sn) = c.session_name else { continue };
            match &caller_key {
                Some(ck) => {
                    if unique_names::compare_key(c.workspace) != *ck {
                        continue;
                    }
                    let full = format!("{}:{target}", c.workspace);
                    if sn == full || sn == target {
                        exact.push(c);
                    } else if unique_names::compare_key(sn) == unique_names::compare_key(&full)
                        || unique_names::compare_key(sn) == target_key
                    {
                        folded.push(c);
                    }
                }
                None => {
                    let Some((_, short)) = sn.split_once(':') else {
                        continue;
                    };
                    if short == target {
                        exact.push(c);
                    } else if unique_names::compare_key(short) == target_key {
                        folded.push(c);
                    }
                }
            }
        }
        if let Some(res) = pick_in_step(target, exact, folded) {
            return res;
        }
    }

    // 5. Folder: `<workspace>:<folder>` in the named workspace, or `<folder>`
    //    in the caller's workspace (or anywhere when called from outside).
    {
        let mut exact = Vec::new();
        let mut folded = Vec::new();
        if let Some((ws_part, folder_part)) = target.split_once(':') {
            let ws_key = unique_names::compare_key(ws_part);
            let folder_key = unique_names::compare_key(folder_part);
            for c in candidates {
                if unique_names::compare_key(c.workspace) != ws_key {
                    continue;
                }
                if c.workspace == ws_part && c.folder == folder_part {
                    exact.push(c);
                } else if unique_names::compare_key(c.folder) == folder_key {
                    folded.push(c);
                }
            }
        } else {
            for c in candidates {
                if let Some(ck) = &caller_key {
                    if unique_names::compare_key(c.workspace) != *ck {
                        continue;
                    }
                }
                if c.folder == target {
                    exact.push(c);
                } else if unique_names::compare_key(c.folder) == target_key {
                    folded.push(c);
                }
            }
        }
        if let Some(res) = pick_in_step(target, exact, folded) {
            return res;
        }
    }

    // Not found: when called from a tab, list whole names in other workspaces
    // whose short name or folder would match.
    let other_workspaces = match &caller_key {
        Some(ck) => candidates
            .iter()
            .filter(|c| unique_names::compare_key(c.workspace) != *ck)
            .filter(|c| {
                let short_matches = c
                    .session_name
                    .and_then(|sn| sn.split_once(':'))
                    .is_some_and(|(_, short)| unique_names::compare_key(short) == target_key);
                let folder_matches = unique_names::compare_key(c.folder) == target_key;
                short_matches || folder_matches
            })
            .map(Candidate::info)
            .collect(),
        None => Vec::new(),
    };

    Err(FindError::NotFound {
        target: target.to_owned(),
        caller_ws: caller_ws.map(str::to_owned),
        other_workspaces,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab<'a>(
        ws_idx: usize,
        tab_idx: usize,
        session_id: Option<u64>,
        tab_id: &'a str,
        workspace: &'a str,
        session_name: Option<&'a str>,
        folder: &'a str,
    ) -> Candidate<'a> {
        Candidate {
            ws_idx,
            tab_idx,
            session_id,
            tab_id,
            workspace,
            session_name,
            folder,
        }
    }

    #[test]
    fn lookup_table_each_step_and_precedence() {
        let u1 = "11111111-1111-1111-1111-111111111111";
        let u2 = "22222222-2222-2222-2222-222222222222";
        let u3 = "33333333-3333-3333-3333-333333333333";
        let u4 = "44444444-4444-4444-4444-444444444444";
        let u5 = "55555555-5555-5555-5555-555555555555";
        let u6 = "66666666-6666-6666-6666-666666666666";
        let u7 = "77777777-7777-7777-7777-777777777777";
        let u8 = "88888888-8888-8888-8888-888888888888";

        let list = vec![
            // Whole name in rusterm
            tab(0, 0, Some(1), u1, "rusterm", Some("rusterm:planner"), "app"),
            // Legacy unprefixed whole name in another workspace (step 3 still finds it until 2b)
            tab(1, 0, Some(2), u2, "notes", Some("legacy"), "dir"),
            // Name with a colon inside
            tab(
                0,
                1,
                Some(3),
                u3,
                "rusterm",
                Some("rusterm:fix:login"),
                "login",
            ),
            // Short name in rusterm vs folder with the same name in rusterm (step 4 beats step 5)
            tab(0, 2, Some(4), u4, "rusterm", Some("rusterm:alpha"), "other"),
            tab(0, 3, Some(5), u5, "rusterm", None, "alpha"),
            // Folder in notes matching name in rusterm
            tab(1, 1, Some(6), u6, "notes", Some("notes:solo"), "planner"),
            // Exact case beats folded case within a step
            tab(0, 4, Some(7), u7, "rusterm", Some("rusterm:CaseTab"), "c1"),
            tab(0, 5, Some(8), u8, "rusterm", Some("rusterm:casetab"), "c2"),
        ];

        // Step 1: number (and missing number never falls through).
        assert_eq!(find(&list, "3", Some("notes")).unwrap().session_id, Some(3));
        assert!(matches!(
            find(&list, "99", Some("rusterm")),
            Err(FindError::SessionNotFound(99))
        ));

        // Step 2: UUID (any letter case; missing UUID never falls through).
        assert_eq!(
            find(&list, &u2.to_uppercase(), Some("rusterm"))
                .unwrap()
                .session_id,
            Some(2)
        );
        assert!(matches!(
            find(
                &list,
                "99999999-9999-9999-9999-999999999999",
                Some("rusterm")
            ),
            Err(FindError::TabIdNotFound(_))
        ));

        // Step 3: whole name in any workspace, including legacy unprefixed and colon inside.
        assert_eq!(
            find(&list, "rusterm:planner", Some("notes"))
                .unwrap()
                .session_id,
            Some(1)
        );
        assert_eq!(
            find(&list, "legacy", Some("rusterm")).unwrap().session_id,
            Some(2)
        );
        assert_eq!(
            find(&list, "rusterm:fix:login", Some("notes"))
                .unwrap()
                .session_id,
            Some(3)
        );

        // Step 4: short name in caller's workspace (including colon inside).
        assert_eq!(
            find(&list, "planner", Some("rusterm")).unwrap().session_id,
            Some(1)
        );
        assert_eq!(
            find(&list, "fix:login", Some("rusterm"))
                .unwrap()
                .session_id,
            Some(3)
        );
        // Step 4 beats step 5 when both name and folder match in caller's workspace.
        assert_eq!(
            find(&list, "alpha", Some("rusterm")).unwrap().session_id,
            Some(4)
        );
        // Exact match beats folded match within step 4.
        assert_eq!(
            find(&list, "CaseTab", Some("rusterm")).unwrap().session_id,
            Some(7)
        );
        assert_eq!(
            find(&list, "casetab", Some("rusterm")).unwrap().session_id,
            Some(8)
        );

        // Step 5: folder `<folder>` in caller's workspace and `<workspace>:<folder>`.
        assert_eq!(
            find(&list, "notes:planner", Some("rusterm"))
                .unwrap()
                .session_id,
            Some(6)
        );
        assert_eq!(
            find(&list, "planner", Some("notes")).unwrap().session_id,
            Some(6)
        );
        assert_eq!(
            find(&list, "login", Some("rusterm")).unwrap().session_id,
            Some(3)
        );

        // Cross-workspace short name refused with hint naming whole name and number.
        let err = find(&list, "solo", Some("rusterm")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("notes:solo (#6)"),
            "expected notes:solo (#6) hint, got: {msg}"
        );

        // External caller: unique short name works; missing fails without hints.
        assert_eq!(find(&list, "solo", None).unwrap().session_id, Some(6));
        assert_eq!(find(&list, "fix:login", None).unwrap().session_id, Some(3));
        assert!(matches!(
            find(&list, "nope", None),
            Err(FindError::NotFound {
                other_workspaces,
                ..
            }) if other_workspaces.is_empty()
        ));

        // Step 3 beats step 4: legacy whole name `planner` in another workspace wins over `rusterm:planner`.
        let with_legacy_planner = vec![
            tab(0, 0, Some(1), u1, "rusterm", Some("rusterm:planner"), "app"),
            tab(1, 0, Some(2), u2, "notes", Some("planner"), "dir"),
        ];
        assert_eq!(
            find(&with_legacy_planner, "planner", Some("rusterm"))
                .unwrap()
                .session_id,
            Some(2)
        );

        // Name looking like folder of another tab: step 3/4 beats step 5.
        let name_vs_folder = vec![
            tab(0, 0, Some(1), u1, "rusterm", Some("notes:box"), "a"),
            tab(1, 0, Some(2), u2, "notes", None, "box"),
        ];
        assert_eq!(
            find(&name_vs_folder, "notes:box", Some("notes"))
                .unwrap()
                .session_id,
            Some(1)
        );

        // Ambiguous in the same step stops and lists both without double prefix.
        let dup = vec![
            tab(0, 0, Some(1), u1, "rusterm", Some("rusterm:rev"), "a"),
            tab(1, 0, Some(2), u2, "notes", Some("notes:rev"), "b"),
        ];
        let err = find(&dup, "rev", None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("ambiguous_target:")
                && msg.contains("rusterm:rev (#1)")
                && msg.contains("notes:rev (#2)")
                && !msg.contains("rusterm:rusterm:"),
            "unexpected ambiguous error: {msg}"
        );

        // Case-insensitive exact-less match still works.
        assert_eq!(
            find(&list, "CASETAB", Some("rusterm")).unwrap_err(),
            FindError::Ambiguous {
                target: "CASETAB".to_owned(),
                matches: vec![list[6].info(), list[7].info()],
            }
        );

        // Not-started tab label uses tab_id.
        let cold = vec![tab(0, 0, None, u1, "rusterm", Some("rusterm:Sleep"), "dir")];
        let err = find(&cold, "sleep", Some("notes")).unwrap_err().to_string();
        assert!(err.contains(&format!("rusterm:Sleep ({u1})")), "{err}");
    }
}
