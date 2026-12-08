use super::filter::Filter;
use super::mailbox::Mailbox;
use super::message::{Message, MessageIden, State};
use super::new_message::NewMessage;
use anyhow::{Context, Result, bail};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, Row};
use sea_query::{
    Alias, Asterisk, ColumnDef, Expr, ExprTrait, Func, Index, IntoIden, Keyword, Order, Query,
    SqliteQueryBuilder, Table, Value,
};
use sea_query_rusqlite::{RusqliteBinder, RusqliteValues};
use std::fs::create_dir_all;
use std::path::Path;

const MAX_CONTENT_LENGTH: usize = 64 * 1024;

// Must be less than 32,766 (max SQLite bindings) / 3 (bindings per row) = 10,922
const INSERT_CHUNK_SIZE: usize = 8192;

fn archived_at_column() -> Alias {
    Alias::new("archived_at")
}

fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|&c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

fn validate_message(message: &NewMessage) -> Result<()> {
    if message.content.is_empty() {
        bail!("content must not be empty");
    }
    if message.content.len() > MAX_CONTENT_LENGTH {
        bail!("content must not exceed {MAX_CONTENT_LENGTH} bytes");
    }

    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub struct MailboxInfo {
    pub name: Mailbox,
    pub message_count: usize,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open the database at `path`, creating it and its parent directories if necessary
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(directory) = path.parent() {
            create_dir_all(directory)
                .context("Failed to create SQLite database parent directory")?;
        }
        let conn = Connection::open(path).context("Failed to open database")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("Failed to enable WAL mode")?;
        Self::init(conn)
    }

    /// Open a private in-memory database
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        let table = Table::create()
            .table(MessageIden::Table)
            .if_not_exists()
            .col(
                ColumnDef::new(MessageIden::Id)
                    .integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(MessageIden::Timestamp)
                    .date_time()
                    .default(Keyword::CurrentTimestamp),
            )
            .col(
                ColumnDef::new(MessageIden::Mailbox)
                    .string()
                    .not_null()
                    .check(Expr::expr(Func::char_length(Expr::col(MessageIden::Mailbox))).gt(0)),
            )
            .col(
                ColumnDef::new(MessageIden::Content)
                    .string()
                    .not_null()
                    .check(Expr::expr(Func::char_length(Expr::col(MessageIden::Content))).gt(0)),
            )
            .col(
                ColumnDef::new(MessageIden::State)
                    .integer()
                    .not_null()
                    .default(Value::Int(Some(0)))
                    .check(
                        Expr::col(MessageIden::State)
                            .gte(0)
                            .and(Expr::col(MessageIden::State).lte(2)),
                    ),
            )
            .col(ColumnDef::new(archived_at_column()).date_time().null())
            .build(SqliteQueryBuilder);
        let index = Index::create()
            .if_not_exists()
            .name("idx_message_state_mailbox")
            .table(MessageIden::Table)
            .col(MessageIden::State)
            .col(MessageIden::Mailbox)
            .build(SqliteQueryBuilder);
        conn.execute_batch(&format!("{table};\n{index};"))
            .context("Failed to create database tables")?;
        Ok(Self { conn })
    }

    /// Add multiple new messages, returning the new messages
    pub fn add_messages(&self, messages: Vec<NewMessage>) -> Result<Vec<Message>> {
        let mut messages = messages;
        for message in &mut messages {
            message.content = sanitize(&message.content);
            validate_message(message)?;
        }

        // Add the messages in reverse order so that the first message in the batch will appear
        // first when the messages are loaded
        let mut rows = messages.into_iter().rev().peekable();
        let mut inserted = Vec::with_capacity(rows.len());
        let tx = self
            .conn
            .unchecked_transaction()
            .context("Failed to begin transaction")?;
        while rows.peek().is_some() {
            let mut statement = Query::insert();
            statement.into_table(MessageIden::Table).columns([
                MessageIden::Mailbox.into_iden(),
                MessageIden::Content.into_iden(),
                MessageIden::State.into_iden(),
                archived_at_column().into_iden(),
            ]);
            for message in rows.by_ref().take(INSERT_CHUNK_SIZE) {
                let state = message.state.unwrap_or(State::Unread);
                statement.values(vec![
                    message.mailbox.into(),
                    message.content.into(),
                    state.into(),
                    inserted_archived_at(state),
                ])?;
            }
            let (sql, values) = statement.returning_all().build_rusqlite(SqliteQueryBuilder);
            inserted.extend(query_messages(&tx, &sql, &values).context("Failed to add messages")?);
        }
        tx.commit().context("Failed to commit transaction")?;

        // Reverse the messages back to the order from the input
        inserted.reverse();
        Ok(inserted)
    }

    /// Load all messages that match the filter, newest first
    pub fn load_messages(&self, filter: Filter) -> Result<Vec<Message>> {
        let (sql, values) = Query::select()
            .column((MessageIden::Table, Asterisk))
            .from(MessageIden::Table)
            .cond_where(filter.get_where())
            .order_by(MessageIden::Id, Order::Desc)
            .build_rusqlite(SqliteQueryBuilder);
        query_messages(&self.conn, &sql, &values).context("Failed to load messages")
    }

    /// Move messages that match the filter into `new_state`, returning the modified messages
    pub fn change_state(&self, filter: Filter, new_state: State) -> Result<Vec<Message>> {
        let (sql, values) = Query::update()
            .table(MessageIden::Table)
            .cond_where(filter.get_where())
            .value(MessageIden::State, new_state)
            .value(archived_at_column(), updated_archived_at(new_state))
            .returning_all()
            .build_rusqlite(SqliteQueryBuilder);
        let mut messages =
            query_messages(&self.conn, &sql, &values).context("Failed to change message states")?;
        // SQLite can't sort RETURNING results
        messages.sort_by_key(|message| std::cmp::Reverse(message.id));
        Ok(messages)
    }

    /// Delete archived messages that were archived at least `days` days ago, returning how many
    /// were deleted
    pub fn delete_expired(&self, days: u32) -> Result<usize> {
        let (sql, values) = Query::delete()
            .from_table(MessageIden::Table)
            .and_where(Expr::col(MessageIden::State).eq(State::Archived))
            .and_where(Expr::cust_with_values(
                "archived_at <= datetime('now', ?)",
                [format!("-{days} days")],
            ))
            .build_rusqlite(SqliteQueryBuilder);
        self.conn
            .execute(&sql, &*values.as_params())
            .context("Failed to delete expired messages")
    }

    /// Given all messages that match the filter, determine the names and sizes of all mailboxes
    /// used by those messages
    pub fn load_mailboxes(&self, filter: Filter) -> Result<Vec<MailboxInfo>> {
        let (sql, values) = Query::select()
            .from(MessageIden::Table)
            .column(MessageIden::Mailbox)
            .cond_where(filter.get_where())
            .expr_as(Func::count(Expr::col(MessageIden::Id)), Alias::new("count"))
            .group_by_col(MessageIden::Mailbox)
            .order_by(MessageIden::Mailbox, Order::Asc)
            .build_rusqlite(SqliteQueryBuilder);
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(&*values.as_params(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))
        })?;
        rows.map(|row| {
            let (name, message_count) = row.context("Failed to load mailboxes")?;
            Ok(MailboxInfo {
                name: name.try_into()?,
                message_count,
            })
        })
        .collect()
    }
}

/// The `archived_at` value for a new message in `state`
fn inserted_archived_at(state: State) -> Expr {
    if state == State::Archived {
        Expr::current_timestamp()
    } else {
        Keyword::Null.into()
    }
}

/// The `archived_at` value for an existing message moving into `state`
fn updated_archived_at(state: State) -> Expr {
    if state == State::Archived {
        Func::coalesce([Expr::col(archived_at_column()), Expr::current_timestamp()]).into()
    } else {
        Keyword::Null.into()
    }
}

/// Run a statement whose rows are whole messages
fn query_messages(conn: &Connection, sql: &str, values: &RusqliteValues) -> Result<Vec<Message>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(&*values.as_params(), message_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn message_from_row(row: &Row) -> rusqlite::Result<Message> {
    use rusqlite::types::Type;

    let conversion_error = |index: usize, sql_type: Type, err: anyhow::Error| {
        rusqlite::Error::FromSqlConversionFailure(index, sql_type, err.into_boxed_dyn_error())
    };
    let mailbox: String = row.get("mailbox")?;
    let state: u32 = row.get("state")?;
    let timestamp: DateTime = row.get("timestamp")?;
    Ok(Message {
        id: row.get("id")?,
        timestamp: timestamp
            .to_zoned(TimeZone::UTC)
            .map_err(|err| conversion_error(1, Type::Text, err.into()))?
            .timestamp(),
        mailbox: mailbox
            .try_into()
            .map_err(|err| conversion_error(2, Type::Text, err))?,
        content: row.get("content")?,
        state: state
            .try_into()
            .map_err(|err| conversion_error(4, Type::Integer, err))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper for creating a `NewMessage` from its parts
    fn make_message(
        mailbox: &str,
        content: &str,
        state: impl Into<Option<State>>,
    ) -> Result<NewMessage> {
        Ok(NewMessage {
            mailbox: mailbox.try_into()?,
            content: content.to_owned(),
            state: state.into(),
        })
    }

    /// Create a database containing several existing messages
    fn get_populated_db() -> Result<Database> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![
            make_message("unread", "unread1", State::Unread)?,
            make_message("unread", "unread2", State::Unread)?,
            make_message("read", "read1", State::Read)?,
            make_message("read", "read2", State::Read)?,
            make_message("read", "read3", State::Read)?,
            make_message("archived", "archive1", State::Archived)?,
        ])?;
        Ok(db)
    }

    #[test]
    fn test_create() {
        assert!(Database::open_in_memory().is_ok());
    }

    #[test]
    fn test_add_many() -> Result<()> {
        let db = Database::open_in_memory()?;
        let messages = db.add_messages(vec![
            make_message("mailbox2", "message2", None)?,
            make_message("mailbox1", "message1", None)?,
            make_message("mailbox1", "message3", None)?,
        ])?;
        assert_eq!(
            messages
                .into_iter()
                .map(|message| message.content)
                .collect::<Vec<_>>(),
            vec!["message2", "message1", "message3"]
        );
        assert_eq!(db.load_messages(Filter::new())?.len(), 3);

        let messages = db.load_messages(Filter::new().with_mailbox("mailbox1".try_into()?))?;
        assert_eq!(messages[0].mailbox.as_ref(), "mailbox1");
        assert_eq!(messages[0].content, "message1");
        assert_eq!(messages[1].mailbox.as_ref(), "mailbox1");
        assert_eq!(messages[1].content, "message3");
        assert_eq!(messages.len(), 2);

        let messages = db.load_messages(Filter::new().with_mailbox("mailbox2".try_into()?))?;
        assert_eq!(messages[0].mailbox.as_ref(), "mailbox2");
        assert_eq!(messages[0].content, "message2");
        assert_eq!(messages.len(), 1);

        Ok(())
    }

    #[test]
    fn test_add_over_bind_limit() -> Result<()> {
        let db = Database::open_in_memory()?;
        let count = 11_000;
        let messages = (0..count)
            .map(|index| make_message("bulk", &format!("msg{index}"), None))
            .collect::<Result<Vec<_>>>()?;
        let inserted = db.add_messages(messages)?;
        assert_eq!(inserted.len(), count);

        let loaded = db.load_messages(Filter::new())?;
        assert_eq!(loaded.len(), count);
        assert_eq!(loaded.first().unwrap().content, "msg0");
        assert_eq!(loaded.last().unwrap().content, format!("msg{}", count - 1));
        Ok(())
    }

    #[test]
    fn test_add_zero() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![])?;
        assert_eq!(db.load_messages(Filter::new())?.len(), 0);
        Ok(())
    }

    #[test]
    fn test_add_invalid() -> Result<()> {
        let db = Database::open_in_memory()?;
        assert!(
            db.add_messages(vec![make_message("mailbox", "", None)?])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn test_load() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(db.load_messages(Filter::new())?.len(), 6);
        Ok(())
    }

    #[test]
    fn test_load_with_mailbox_filter() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("unread".try_into()?))?
                .len(),
            2
        );
        Ok(())
    }

    #[test]
    fn test_load_with_states_filter() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(
            db.load_messages(Filter::new().with_states(vec![State::Read, State::Archived]))?
                .len(),
            4
        );
        Ok(())
    }

    #[test]
    fn test_load_with_sub_mailbox_filters() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![
            make_message("a", "message", None)?,
            make_message("ab", "message", None)?,
            make_message("a/b", "message", None)?,
            make_message("a/c", "message", None)?,
            make_message("a/b/c", "message", None)?,
            make_message("a/c/b", "message", None)?,
        ])?;
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("a".try_into()?))?
                .len(),
            5
        );
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("a/b".try_into()?))?
                .len(),
            2
        );
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("a/b/c".try_into()?))?
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn test_load_mailbox_literal() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![
            make_message("axb", "message", None)?,
            make_message("axb/child", "message", None)?,
            make_message("a*[?]", "message", None)?,
            make_message("a*[?]/child", "message", None)?,
            make_message("ab[c]/child", "message", None)?,
            make_message("⭐", "message", None)?,
            make_message("⭐/child", "message", None)?,
        ])?;
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("a*[?]".try_into()?))?
                .len(),
            2
        );
        assert_eq!(
            db.load_messages(Filter::new().with_mailbox("⭐".try_into()?))?
                .len(),
            2
        );
        Ok(())
    }

    #[test]
    fn test_read() -> Result<()> {
        let db = get_populated_db()?;
        db.change_state(Filter::new().with_states(vec![State::Unread]), State::Read)?;
        assert_eq!(
            db.load_messages(Filter::new().with_states(vec![State::Read]))?
                .len(),
            5
        );
        Ok(())
    }

    #[test]
    fn test_archive() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(
            db.change_state(
                Filter::new().with_states(vec![State::Unread, State::Read]),
                State::Archived,
            )?
            .len(),
            5
        );
        assert_eq!(
            db.load_messages(Filter::new().with_states(vec![State::Archived]))?
                .len(),
            6
        );
        Ok(())
    }

    #[test]
    fn test_load_mailboxes() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(
            db.load_mailboxes(Filter::new())?,
            vec![
                MailboxInfo {
                    name: "archived".try_into()?,
                    message_count: 1
                },
                MailboxInfo {
                    name: "read".try_into()?,
                    message_count: 3
                },
                MailboxInfo {
                    name: "unread".try_into()?,
                    message_count: 2
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn test_load_mailboxes_with_filter() -> Result<()> {
        let db = get_populated_db()?;
        assert_eq!(
            db.load_mailboxes(Filter::new().with_states(vec![State::Unread]))?,
            vec![MailboxInfo {
                name: "unread".try_into()?,
                message_count: 2
            }]
        );
        Ok(())
    }

    #[test]
    fn test_load_with_search() -> Result<()> {
        let db = get_populated_db()?;
        let messages = db.load_messages(Filter::new().with_search(String::from("read")))?;
        assert_eq!(messages.len(), 5);
        Ok(())
    }

    #[test]
    fn test_load_with_search_case() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![
            make_message("mailbox", "Message1", None)?,
            make_message("mailbox", "messagé2", None)?,
        ])?;
        let load = |s: &str| db.load_messages(Filter::new().with_search(s.to_owned()));
        assert_eq!(load("message1")?.len(), 1);
        assert_eq!(load("MESSAGE1")?.len(), 1);
        assert_eq!(load("messagé")?.len(), 1);
        assert_eq!(load("MESSAGÉ")?.len(), 0);
        Ok(())
    }

    #[test]
    fn test_load_with_search_literal_wildcards() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.add_messages(vec![
            make_message("mailbox", "message%1", None)?,
            make_message("mailbox", "message01", None)?,
            make_message("mailbox", "message_2", None)?,
            make_message("mailbox", "messagex2", None)?,
            make_message("mailbox", "message*3", None)?,
        ])?;
        let load = |s: &str| db.load_messages(Filter::new().with_search(s.to_owned()));
        assert_eq!(load("e%1")?.len(), 1);
        assert_eq!(load("e_2")?.len(), 1);
        assert_eq!(load("*")?.len(), 1);
        Ok(())
    }

    #[test]
    fn test_load_mailboxes_with_search() -> Result<()> {
        let db = get_populated_db()?;
        let mailboxes = db.load_mailboxes(Filter::new().with_search(String::from("archive")))?;
        assert_eq!(mailboxes.len(), 1);
        assert_eq!(mailboxes[0].name.as_ref(), "archived");
        Ok(())
    }

    /// Pretend `days` days have passed since every archived message was archived
    fn advance_days(db: &Database, days: u32) -> Result<()> {
        db.conn.execute(
            "UPDATE message SET archived_at = datetime(archived_at, ?) WHERE archived_at IS NOT NULL",
            [format!("-{days} days")],
        )?;
        Ok(())
    }

    fn contents(db: &Database) -> Result<Vec<String>> {
        Ok(db
            .load_messages(Filter::new())?
            .into_iter()
            .map(|message| message.content)
            .collect())
    }

    #[test]
    fn test_archived_messages_expire() -> Result<()> {
        let db = get_populated_db()?;
        advance_days(&db, 89)?;
        assert_eq!(db.delete_expired(90)?, 0);
        advance_days(&db, 2)?;
        assert_eq!(db.delete_expired(90)?, 1);
        assert_eq!(
            contents(&db)?,
            vec!["unread1", "unread2", "read1", "read2", "read3"]
        );
        Ok(())
    }

    #[test]
    fn test_archiving_starts_clock() -> Result<()> {
        let db = get_populated_db()?;
        db.change_state(
            Filter::new().with_states(vec![State::Unread]),
            State::Archived,
        )?;
        advance_days(&db, 91)?;
        assert_eq!(db.delete_expired(90)?, 3);
        Ok(())
    }

    #[test]
    fn test_unarchiving_resets_clock() -> Result<()> {
        let db = get_populated_db()?;
        advance_days(&db, 100)?;
        db.change_state(Filter::new(), State::Read)?;
        db.change_state(Filter::new(), State::Archived)?;
        assert_eq!(db.delete_expired(90)?, 0);
        Ok(())
    }

    #[test]
    fn test_rearchiving_keeps_clock() -> Result<()> {
        let db = get_populated_db()?;
        advance_days(&db, 100)?;
        db.change_state(Filter::new(), State::Archived)?;
        assert_eq!(db.delete_expired(90)?, 1);
        assert_eq!(
            contents(&db)?,
            vec!["unread1", "unread2", "read1", "read2", "read3"]
        );
        Ok(())
    }

    #[test]
    fn test_sanitize() {
        assert_eq!(sanitize("foo\x1b[2J\tbar\r\nbaz"), "foo[2J\tbar\nbaz");
        assert_eq!(sanitize("plain ⭐"), "plain ⭐");
    }

    #[test]
    fn test_validate() {
        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: String::new(),
                state: None,
            })
            .is_err()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: String::from("message"),
                state: None,
            })
            .is_ok()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: "a".repeat(MAX_CONTENT_LENGTH),
                state: None,
            })
            .is_ok()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: "a".repeat(MAX_CONTENT_LENGTH + 1),
                state: None,
            })
            .is_err()
        );
    }
}
