use crate::Backend;
use crate::database::MailboxInfo;
use crate::filter::Filter;
use crate::message::{Message, MessageIden, State};
use crate::new_message::NewMessage;
use anyhow::{Context, Result};
use sea_query::{
    Alias, Asterisk, ColumnDef, Expr, Func, Index, Keyword, Order, Query, SqliteQueryBuilder,
    Table, Value,
};
use sea_query_binder::SqlxBinder;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Row, SqlitePool, query};
use std::fs::create_dir_all;
use std::path::PathBuf;

pub struct SqliteBackend {
    pool: SqlitePool,
}

impl SqliteBackend {
    /// Create a new `SqliteBackend` instance
    pub async fn new(db_path: PathBuf) -> Result<Self> {
        if let Some(directory) = db_path.parent() {
            create_dir_all(directory)
                .context("Failed to create SQLite database parent directory")?;
        }
        let options = SqliteConnectOptions::new()
            .filename(db_path)
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true);

        let pool = SqlitePool::connect_with(options)
            .await
            .context("Failed to open database")?;
        let backend = Self { pool };
        backend.init().await?;
        Ok(backend)
    }

    /// Create a new `SqliteBackend` instance for testing that is backed by a uniquely temporary file
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn new_test() -> Result<Self> {
        use std::env::temp_dir;
        use std::sync::atomic::{AtomicU32, Ordering};

        static INDEX: AtomicU32 = AtomicU32::new(0);

        let db_dir = temp_dir().join("mailbox");
        create_dir_all(db_dir.clone())
            .context("Failed to create SQLite database parent directory")?;
        let db_path = db_dir.join(format!(
            "mailbox-{}.db",
            INDEX.fetch_add(1, Ordering::Relaxed)
        ));

        let options = SqliteConnectOptions::new()
            .filename(db_path)
            // Disable WAL during testing so that tests that write to the database
            // and then immediately read from the database will pass
            .journal_mode(SqliteJournalMode::Delete)
            .create_if_missing(true);

        let pool = SqlitePool::connect_with(options)
            .await
            .context("Failed to open database")?;
        let backend = Self { pool };

        // Reset the database
        let sql = Table::drop()
            .table(MessageIden::Table)
            .if_exists()
            .build(SqliteQueryBuilder);
        query(&sql)
            .execute(&backend.pool)
            .await
            .context("Failed to delete database table")?;

        backend.init().await?;

        Ok(backend)
    }

    /// Initialize the database and create the necessary tables
    pub async fn init(&self) -> Result<()> {
        let sql = Table::create()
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
            .build(SqliteQueryBuilder);
        query(&sql)
            .execute(&self.pool)
            .await
            .context("Failed to create database tables")?;

        let sql = Index::create()
            .if_not_exists()
            .name("idx_message_state_mailbox")
            .table(MessageIden::Table)
            .col(MessageIden::State)
            .col(MessageIden::Mailbox)
            .build(SqliteQueryBuilder);
        query(&sql)
            .execute(&self.pool)
            .await
            .context("Failed to create database indexes")?;
        Ok(())
    }
}

impl Backend for SqliteBackend {
    async fn add_messages(&self, messages: Vec<NewMessage>) -> Result<Vec<Message>> {
        // Must be less than 32,766 (max SQLite bindings) / 3 (bindings per row) = 10,922
        const INSERT_CHUNK_SIZE: usize = 8192;

        if messages.is_empty() {
            // The SQL query will be malformed if there are no messages to add, so bail
            return Ok(vec![]);
        }

        // Add the messages in reverse order so that the first message in the batch will appear
        // first when the messages are loaded
        let mut rows = messages.into_iter().rev().peekable();
        let mut inserted = Vec::with_capacity(rows.len());
        let mut tx = self
            .pool
            .begin()
            .await
            .context("Failed to begin transaction")?;
        while rows.peek().is_some() {
            let mut statement = Query::insert();
            statement.into_table(MessageIden::Table).columns([
                MessageIden::Mailbox,
                MessageIden::Content,
                MessageIden::State,
            ]);
            for message in rows.by_ref().take(INSERT_CHUNK_SIZE) {
                statement.values(vec![
                    message.mailbox.into(),
                    message.content.into(),
                    message.state.unwrap_or(State::Unread).into(),
                ])?;
            }
            let (sql, values) = statement.returning_all().build_sqlx(SqliteQueryBuilder);

            let messages = sqlx::query_as_with::<_, Message, _>(&sql, values)
                .fetch_all(&mut *tx)
                .await
                .context("Failed to add messages")?;
            inserted.extend(messages);
        }
        tx.commit().await.context("Failed to commit transaction")?;

        // Reverse the messages back to the order from the input
        inserted.reverse();
        Ok(inserted)
    }

    async fn load_messages(&self, filter: Filter) -> Result<Vec<Message>> {
        let (sql, values) = Query::select()
            .column((MessageIden::Table, Asterisk))
            .from(MessageIden::Table)
            .cond_where(filter.get_where())
            .order_by(MessageIden::Id, Order::Desc)
            .build_sqlx(SqliteQueryBuilder);

        sqlx::query_as_with::<_, Message, _>(&sql, values)
            .fetch_all(&self.pool)
            .await
            .context("Failed to load messages")
    }

    async fn change_state(&self, filter: Filter, new_state: State) -> Result<Vec<Message>> {
        let (sql, values) = Query::update()
            .table(MessageIden::Table)
            .cond_where(filter.get_where())
            .value::<_, u32>(MessageIden::State, new_state.into())
            .returning_all()
            .build_sqlx(SqliteQueryBuilder);

        let mut messages = sqlx::query_as_with::<_, Message, _>(&sql, values)
            .fetch_all(&self.pool)
            .await
            .context("Failed to change message states")?;
        // Sort the messages manually since SQLite doesn't support sorting RETURNING results
        messages.sort_by_key(|message| -message.timestamp.and_utc().timestamp());
        Ok(messages)
    }

    async fn delete_messages(&self, filter: Filter) -> Result<Vec<Message>> {
        let (sql, values) = Query::delete()
            .from_table(MessageIden::Table)
            .returning_all()
            .cond_where(filter.get_where())
            .build_sqlx(SqliteQueryBuilder);

        let mut messages = sqlx::query_as_with::<_, Message, _>(&sql, values)
            .fetch_all(&self.pool)
            .await
            .context("Failed to clear messages")?;
        // Sort the messages manually since SQLite doesn't support sorting RETURNING results
        messages.sort_by_key(|message| -message.timestamp.and_utc().timestamp());
        Ok(messages)
    }

    async fn load_mailboxes(&self, filter: Filter) -> Result<Vec<MailboxInfo>> {
        let (sql, values) = Query::select()
            .from(MessageIden::Table)
            .column(MessageIden::Mailbox)
            .cond_where(filter.get_where())
            .expr_as(Func::count(Expr::col(MessageIden::Id)), Alias::new("count"))
            .group_by_col(MessageIden::Mailbox)
            .order_by(MessageIden::Mailbox, Order::Asc)
            .distinct()
            .build_sqlx(SqliteQueryBuilder);
        let rows = sqlx::query_with(&sql, values)
            .fetch_all(&self.pool)
            .await
            .context("Failed to load mailboxes")?;
        let mailboxes = rows
            .iter()
            .map(|row| {
                Ok(MailboxInfo {
                    name: row.try_get::<String, _>("mailbox")?.try_into()?,
                    message_count: row.try_get::<i64, _>("count")?.try_into()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(mailboxes)
    }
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

    /// Create an Sqlite backend containing several existing messages
    async fn get_populated_backend() -> Result<SqliteBackend> {
        let backend = SqliteBackend::new_test().await?;
        backend
            .add_messages(vec![
                make_message("unread", "unread1", State::Unread)?,
                make_message("unread", "unread2", State::Unread)?,
                make_message("read", "read1", State::Read)?,
                make_message("read", "read2", State::Read)?,
                make_message("read", "read3", State::Read)?,
                make_message("archived", "archive1", State::Archived)?,
            ])
            .await?;
        Ok(backend)
    }

    #[tokio::test]
    async fn test_create() {
        assert!(SqliteBackend::new_test().await.is_ok());
    }

    #[tokio::test]
    async fn test_add_many() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        let messages = backend
            .add_messages(vec![
                make_message("mailbox2", "message2", None)?,
                make_message("mailbox1", "message1", None)?,
                make_message("mailbox1", "message3", None)?,
            ])
            .await?;
        assert_eq!(
            messages
                .into_iter()
                .map(|message| message.content)
                .collect::<Vec<_>>(),
            vec!["message2", "message1", "message3"]
        );
        assert_eq!(backend.load_messages(Filter::new()).await?.len(), 3);

        let messages = backend
            .load_messages(Filter::new().with_mailbox("mailbox1".try_into()?))
            .await?;
        assert_eq!(messages[0].mailbox.as_ref(), "mailbox1");
        assert_eq!(messages[0].content, "message1");
        assert_eq!(messages[1].mailbox.as_ref(), "mailbox1");
        assert_eq!(messages[1].content, "message3");
        assert_eq!(messages.len(), 2);

        let messages = backend
            .load_messages(Filter::new().with_mailbox("mailbox2".try_into()?))
            .await?;
        assert_eq!(messages[0].mailbox.as_ref(), "mailbox2");
        assert_eq!(messages[0].content, "message2");
        assert_eq!(messages.len(), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_add_over_bind_limit() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        let count = 11_000;
        let messages = (0..count)
            .map(|index| make_message("bulk", &format!("msg{index}"), None))
            .collect::<Result<Vec<_>>>()?;
        let inserted = backend.add_messages(messages).await?;
        assert_eq!(inserted.len(), count);

        let loaded = backend.load_messages(Filter::new()).await?;
        assert_eq!(loaded.len(), count);
        assert_eq!(loaded.first().unwrap().content, "msg0");
        assert_eq!(loaded.last().unwrap().content, format!("msg{}", count - 1));
        Ok(())
    }

    #[tokio::test]
    async fn test_add_zero() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        backend.add_messages(vec![]).await?;
        assert_eq!(backend.load_messages(Filter::new()).await?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_add_invalid() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        assert!(
            backend
                .add_messages(vec![make_message("mailbox", "", None)?])
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_load() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(backend.load_messages(Filter::new()).await?.len(), 6);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_mailbox_filter() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("unread".try_into()?))
                .await?
                .len(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_states_filter() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend
                .load_messages(Filter::new().with_states(vec![State::Read, State::Archived]))
                .await?
                .len(),
            4
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_sub_mailbox_filters() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        backend
            .add_messages(vec![
                make_message("a", "message", None)?,
                make_message("ab", "message", None)?,
                make_message("a/b", "message", None)?,
                make_message("a/c", "message", None)?,
                make_message("a/b/c", "message", None)?,
                make_message("a/c/b", "message", None)?,
            ])
            .await?;
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("a".try_into()?))
                .await?
                .len(),
            5
        );
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("a/b".try_into()?))
                .await?
                .len(),
            2
        );
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("a/b/c".try_into()?))
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_load_mailbox_literal() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        backend
            .add_messages(vec![
                make_message("axb", "message", None)?,
                make_message("axb/child", "message", None)?,
                make_message("a*[?]", "message", None)?,
                make_message("a*[?]/child", "message", None)?,
                make_message("ab[c]/child", "message", None)?,
                make_message("⭐", "message", None)?,
                make_message("⭐/child", "message", None)?,
            ])
            .await?;
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("a*[?]".try_into()?))
                .await?
                .len(),
            2
        );
        assert_eq!(
            backend
                .load_messages(Filter::new().with_mailbox("⭐".try_into()?))
                .await?
                .len(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_read() -> Result<()> {
        let backend = get_populated_backend().await?;
        backend
            .change_state(Filter::new().with_states(vec![State::Unread]), State::Read)
            .await?;
        assert_eq!(
            backend
                .load_messages(Filter::new().with_states(vec![State::Read]))
                .await?
                .len(),
            5
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_archive() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend
                .change_state(
                    Filter::new().with_states(vec![State::Unread, State::Read]),
                    State::Archived,
                )
                .await?
                .len(),
            5
        );
        assert_eq!(
            backend
                .load_messages(Filter::new().with_states(vec![State::Archived]))
                .await?
                .len(),
            6
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_delete() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend
                .delete_messages(Filter::new().with_states(vec![State::Unread, State::Read]))
                .await?
                .len(),
            5
        );
        assert_eq!(backend.load_messages(Filter::new()).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_mailboxes() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend.load_mailboxes(Filter::new()).await?,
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

    #[tokio::test]
    async fn test_load_mailboxes_with_filter() -> Result<()> {
        let backend = get_populated_backend().await?;
        assert_eq!(
            backend
                .load_mailboxes(Filter::new().with_states(vec![State::Unread]))
                .await?,
            vec![MailboxInfo {
                name: "unread".try_into()?,
                message_count: 2
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_search() -> Result<()> {
        let backend = get_populated_backend().await?;
        let messages = backend
            .load_messages(Filter::new().with_search(String::from("read")))
            .await?;
        assert_eq!(messages.len(), 5);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_search_case() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        backend
            .add_messages(vec![
                make_message("mailbox", "Message1", None)?,
                make_message("mailbox", "messagé2", None)?,
            ])
            .await?;
        let load = |s: &str| backend.load_messages(Filter::new().with_search(s.to_owned()));
        assert_eq!(load("message1").await?.len(), 1);
        assert_eq!(load("MESSAGE1").await?.len(), 1);
        assert_eq!(load("messagé").await?.len(), 1);
        assert_eq!(load("MESSAGÉ").await?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_with_search_literal_wildcards() -> Result<()> {
        let backend = SqliteBackend::new_test().await?;
        backend
            .add_messages(vec![
                make_message("mailbox", "message%1", None)?,
                make_message("mailbox", "message01", None)?,
                make_message("mailbox", "message_2", None)?,
                make_message("mailbox", "messagex2", None)?,
                make_message("mailbox", "message*3", None)?,
            ])
            .await?;
        let load = |s: &str| backend.load_messages(Filter::new().with_search(s.to_owned()));
        assert_eq!(load("e%1").await?.len(), 1);
        assert_eq!(load("e_2").await?.len(), 1);
        assert_eq!(load("*").await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_mailboxes_with_search() -> Result<()> {
        let backend = get_populated_backend().await?;
        let mailboxes = backend
            .load_mailboxes(Filter::new().with_search(String::from("archive")))
            .await?;
        assert_eq!(mailboxes.len(), 1);
        assert_eq!(mailboxes[0].name.as_ref(), "archived");
        Ok(())
    }
}
