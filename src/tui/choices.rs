//! The list a slash command without an argument opens in the bottom dock
//! (`tests/formal/choice_list.qnt`).

use crate::models::Choice;

/// What the open list chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListKind {
    Model,
    Effort,
    Mode,
    Plan,
    /// The first step of `/show`: the category.
    Show,
    /// The second step of `/show`: the mode of that category.
    ShowMode(&'static str),
    /// The Providers of `/login`.
    Login,
    /// The Providers `/logout` can remove.
    Logout,
    /// The servers of `/mcp`.
    Mcp,
    /// What `/mcp` can do with one server.
    McpActions,
}

pub(crate) const SHOW_CATEGORIES: [&str; 3] = ["tool", "output", "thought"];

impl ListKind {
    pub(crate) fn title(self) -> String {
        match self {
            Self::Model => "/model".to_string(),
            Self::Effort => "/effort".to_string(),
            Self::Mode => "/mode".to_string(),
            Self::Plan => "/plan".to_string(),
            Self::Show => "/show".to_string(),
            Self::ShowMode(category) => format!("/show {category}"),
            Self::Login => "/login".to_string(),
            Self::Logout => "/logout".to_string(),
            Self::Mcp | Self::McpActions => "/mcp".to_string(),
        }
    }

    /// A list of Providers: it belongs to no Session, marks the logged-in
    /// ones, and Esc on it cancels the login.
    pub(crate) fn is_auth(self) -> bool {
        matches!(self, Self::Login | Self::Logout)
    }

    /// The arguments to choose from; `/model` asks jcode for its own.
    fn fixed(self) -> &'static [&'static str] {
        match self {
            Self::Model | Self::Login | Self::Logout | Self::Mcp | Self::McpActions => &[],
            Self::Effort => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
            Self::Mode => &["interactive", "plangoal"],
            Self::Plan => &["on", "off"],
            Self::Show => &SHOW_CATEGORIES,
            Self::ShowMode(_) => &["hidden", "rolling", "full"],
        }
    }
}

#[derive(Debug)]
pub(crate) struct ChoiceList {
    pub kind: ListKind,
    /// The Session it was opened for; the list closes when another one shows.
    pub session_id: Option<String>,
    /// The request whose reply fills the list, while it is loading.
    pub loading: Option<u64>,
    /// The server whose actions these are.
    pub subject: String,
    items: Vec<Choice>,
    pub filter: String,
    /// Highlighted row of [`Self::matches`].
    pub cursor: usize,
}

impl ChoiceList {
    pub(crate) fn new(kind: ListKind, session_id: Option<String>) -> Self {
        let items = kind
            .fixed()
            .iter()
            .map(|word| Choice {
                value: (*word).to_string(),
                name: (*word).to_string(),
                ..Choice::default()
            })
            .collect();
        Self {
            kind,
            session_id,
            loading: None,
            subject: String::new(),
            items,
            filter: String::new(),
            cursor: 0,
        }
    }

    /// Take the loaded models and highlight the current one.
    pub(crate) fn fill(&mut self, items: Vec<Choice>) {
        self.loading = None;
        self.items = items;
        let current = self.matches().position(|item| item.current);
        self.cursor = current.unwrap_or(0);
    }

    /// Take the loaded Providers; their mark is not a current choice, so the
    /// highlight starts at the first row.
    pub(crate) fn fill_unmarked(&mut self, items: Vec<Choice>) {
        self.loading = None;
        self.items = items;
        self.cursor = 0;
    }

    /// The rows that contain every word of the filter in their name or
    /// provider, ignoring case.
    pub(crate) fn matches(&self) -> impl Iterator<Item = &Choice> {
        let words: Vec<_> = self
            .filter
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.items.iter().filter(move |item| {
            let name = item.name.to_lowercase();
            let provider = item.provider.to_lowercase();
            words
                .iter()
                .all(|word| name.contains(word) || provider.contains(word))
        })
    }

    pub(crate) fn selected(&self) -> Option<&Choice> {
        self.matches().nth(self.cursor)
    }

    pub(crate) fn move_cursor(&mut self, up: bool) {
        let last = self.matches().count().saturating_sub(1);
        self.cursor = if up {
            self.cursor.saturating_sub(1)
        } else {
            (self.cursor + 1).min(last)
        };
    }

    /// Change the filter; the highlight returns to the first match.
    pub(crate) fn edit_filter(&mut self, edit: impl FnOnce(&mut String)) {
        edit(&mut self.filter);
        self.cursor = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(filter: &str) -> Vec<String> {
        let mut list = ChoiceList::new(ListKind::Model, None);
        list.fill(
            [
                ("claude-opus-5-6", "Anthropic"),
                ("claude-sonnet-5-6", "Anthropic"),
                ("gpt-5.5", "OpenAI"),
            ]
            .map(|(name, provider)| Choice {
                name: name.into(),
                provider: provider.into(),
                ..Choice::default()
            })
            .into(),
        );
        list.edit_filter(|text| text.push_str(filter));
        list.matches().map(|choice| choice.name.clone()).collect()
    }

    #[test]
    fn every_word_of_the_filter_must_match_the_name_or_the_provider() {
        for filter in [
            "opus 5-6",
            "5-6 opus",
            "OpUs 5-6",
            "  opus   5-6  ",
            "opus anthropic",
        ] {
            assert_eq!(names(filter), ["claude-opus-5-6"], "{filter:?}");
        }
        assert_eq!(names("5-6"), ["claude-opus-5-6", "claude-sonnet-5-6"]);
        assert_eq!(names("   ").len(), 3);
        assert_eq!(names("opus zz"), Vec::<String>::new());
    }
}
