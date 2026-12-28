//! What a restart or a stop would take from the user: the tabs that end with
//! the window, and the Claude conversations that could not be resumed (#125).

use crate::stop_check::Missing;

/// The warning line of the stop confirmation, when some id is missing.
pub(crate) fn missing_line(missing: &Missing) -> Option<String> {
    const NAMED: usize = 3;
    let names = &missing.names;
    let count = names.len();
    let (noun, have) = match count {
        0 => return None,
        1 => ("conversation", "has"),
        _ => ("conversations", "have"),
    };
    let why = if missing.doubt {
        "may not be resumed automatically".to_owned()
    } else {
        format!("{have} no saved id and cannot be resumed automatically")
    };
    let mut list = crate::stop_check::on_one_line(&names[..count.min(NAMED)]).join(", ");
    if count > NAMED {
        list.push_str(&format!(" and {} more", count - NAMED));
    }
    Some(format!("{count} Claude {noun} {why}: {list}."))
}

/// The tabs that end when the window closes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WouldEnd {
    /// Private terminals, which never run in rustermd.
    pub private: usize,
    /// Tabs that run in the window because no rustermd is reachable.
    pub in_window: usize,
}

impl WouldEnd {
    pub(crate) fn total(self) -> usize {
        self.private + self.in_window
    }
}

/// `live` is every running session, `private` those of them that are private
/// terminals.
pub(crate) fn would_end(daemon: bool, live: usize, private: usize) -> WouldEnd {
    WouldEnd {
        private,
        in_window: if daemon {
            0
        } else {
            live.saturating_sub(private)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Missing {
        Missing {
            names: list.iter().map(|name| (*name).to_owned()).collect(),
            doubt: false,
        }
    }

    #[test]
    fn the_line_names_up_to_three_and_counts_the_rest() {
        assert_eq!(missing_line(&names(&[])), None);
        assert_eq!(
            missing_line(&names(&["a"])).unwrap(),
            "1 Claude conversation has no saved id and cannot be resumed automatically: a."
        );
        assert_eq!(
            missing_line(&names(&["rusterm:links", "weave:console"])).unwrap(),
            "2 Claude conversations have no saved id and cannot be resumed automatically: \
             rusterm:links, weave:console."
        );
        assert_eq!(
            missing_line(&names(&["a", "b", "c", "d", "e"])).unwrap(),
            "5 Claude conversations have no saved id and cannot be resumed automatically: \
             a, b, c and 2 more."
        );
    }

    #[test]
    fn with_rustermd_only_private_terminals_end() {
        assert_eq!(
            would_end(true, 9, 2),
            WouldEnd {
                private: 2,
                in_window: 0
            }
        );
        assert_eq!(would_end(true, 9, 0).total(), 0);
    }

    #[test]
    fn without_rustermd_every_tab_ends() {
        assert_eq!(
            would_end(false, 3, 1),
            WouldEnd {
                private: 1,
                in_window: 2
            }
        );
    }
}
