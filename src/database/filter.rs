use super::mailbox::Mailbox;
use super::message::{Id, MessageIden, State};
use sea_query::extension::sqlite::SqliteExpr;
use sea_query::{Cond, Condition, Expr, ExprTrait};

/// Escape GLOB metacharacters
fn escape_glob(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '*' | '?' | '[') {
            escaped.push('[');
            escaped.push(c);
            escaped.push(']');
        } else {
            escaped.push(c);
        }
    }
    escaped
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[must_use]
pub struct Filter {
    ids: Option<Vec<Id>>,
    mailbox: Option<Mailbox>,
    states: Option<Vec<State>>,
    search: Option<String>,
}

/// Filter is a consistent interface for filtering messages in Database methods.
/// It utilizes the builder pattern.
impl Filter {
    /// Create a new message filter
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a mailbox filter
    pub fn with_mailbox(mut self, mailbox: Mailbox) -> Self {
        self.mailbox = Some(mailbox);
        self
    }

    /// Add a mailbox filter if the option is Some
    pub fn with_mailbox_option(self, mailbox: Option<Mailbox>) -> Self {
        match mailbox {
            Some(mailbox) => self.with_mailbox(mailbox),
            None => self,
        }
    }

    /// Add a states filter
    pub fn with_states(mut self, states: Vec<State>) -> Self {
        self.states = Some(states);
        self
    }

    /// Add a case-insensitive content search
    pub fn with_search(mut self, search: String) -> Self {
        self.search = Some(search);
        self
    }

    /// Add a content search if the option is Some
    pub fn with_search_option(self, search: Option<String>) -> Self {
        match search {
            Some(search) => self.with_search(search),
            None => self,
        }
    }

    /// Add IDs to a filter
    pub fn with_ids(mut self, ids: Vec<Id>) -> Self {
        self.ids = Some(ids);
        self
    }

    /// Generate a sea-query where expression message filter
    #[must_use]
    pub fn get_where(self) -> Condition {
        Cond::all()
            .add_option(self.ids.map(|ids| Expr::col(MessageIden::Id).is_in(ids)))
            .add_option(self.mailbox.map(|mailbox| {
                Cond::any()
                    .add(Expr::col(MessageIden::Mailbox).eq(mailbox.as_ref()))
                    .add(
                        Expr::col(MessageIden::Mailbox)
                            .glob(format!("{}/*", escape_glob(mailbox.as_ref()))),
                    )
            }))
            .add_option(
                self.states
                    .map(|states| Expr::col(MessageIden::State).is_in(states.iter().copied())),
            )
            .add_option(self.search.map(|search| {
                Expr::cust_with_values("instr(lower(content), lower(?)) > 0", [search])
            }))
    }
}
