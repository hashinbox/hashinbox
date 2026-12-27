//! A tour of `dsql`: a notes table, written and read the way an
//! application would. Run: `cargo run -p dsql --example tour`, with
//! `DSQL_TEST_DATABASE_URL` a disposable database.

use error::Wrap as _;
use std::{fmt, str::FromStr};

use decimal::Decimal;
use diesel::sql_types::{BigInt, Text};
use dsql::{Conn, Cursor, Json, Keyed, Page, Paged as _, begin, prelude::*, read};

#[allow(missing_docs, reason = "diesel's generated schema")]
mod schema {
    diesel::table! {
        note (id) {
            id -> Text,
            body -> Text,
            tags -> Text,
            at -> BigInt,
            price -> Nullable<dsql::sql_types::Amount>,
        }
    }
}
use schema::note;

/// An id stored as text: `Display` out, `FromStr` in.
#[derive(
    Clone, Debug, PartialEq, Eq, diesel::expression::AsExpression, diesel::deserialize::FromSqlRow,
)]
#[diesel(sql_type = Text)]
struct NoteId(String);
dsql::text!(NoteId);

impl fmt::Display for NoteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An id is a cursor as it is.
impl Cursor for NoteId {
    fn encode(&self) -> String {
        self.0.clone()
    }

    fn decode(text: &str) -> Option<Self> {
        Some(Self(text.to_owned()))
    }
}

impl FromStr for NoteId {
    type Err = std::convert::Infallible;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(Self(text.to_owned()))
    }
}

/// A row: its tags a JSON list, its price exact (`decimal::Decimal`, no
/// `String` in between).
#[derive(Debug, Queryable, Selectable, Insertable)]
#[diesel(table_name = note)]
struct Note {
    id: NoteId,
    body: String,
    tags: Json<Vec<String>>,
    at: i64,
    price: Option<Decimal>,
}

impl Note {
    fn new(id: &str, body: &str, tags: &[&str], at: i64) -> Self {
        Self {
            id: NoteId(id.into()),
            body: body.into(),
            tags: Json(tags.iter().map(|tag| (*tag).to_owned()).collect()),
            at,
            price: None,
        }
    }

    fn priced(mut self, price: &str) -> Self {
        self.price = Some(price.parse().expect("a decimal"));
        self
    }
}

/// Its place in the list: `(at, id)`.
impl Keyed for Note {
    type Key = (i64, NoteId);

    fn key(&self) -> Self::Key {
        (self.at, self.id.clone())
    }
}

/// Every price added exactly: `SUM_DECIMAL`, never SQL's float `SUM`.
async fn total_price(conn: &mut Conn) -> QueryResult<Decimal> {
    note::table
        .select(dsql::sum_decimal(note::price))
        .get_result(conn)
        .await
}

// --- The model: each function takes a connection, pooled or in a transaction.

/// Inserts `notes` in one transaction, or in the caller's: all rows in one
/// go (`insert_all`), never a loop of single inserts.
async fn insert(conn: &mut Conn, notes: Vec<Note>) -> error::Result<()> {
    begin(conn, async |tx| {
        note::table.insert_all(tx, notes).await?;
        Ok(())
    })
    .await
}

/// One note.
async fn find(conn: &mut Conn, id: &NoteId) -> QueryResult<Option<Note>> {
    note::table
        .find(id)
        .select(Note::as_select())
        .first(conn)
        .await
        .optional()
}

/// At most `page.limit` notes after `page.after`, by `(at, id)`.
async fn find_page(conn: &mut Conn, page: Page<(i64, NoteId)>) -> QueryResult<Vec<Note>> {
    let mut query = note::table
        .select(Note::as_select())
        .order((note::at, note::id))
        .limit(page.limit)
        .into_boxed();
    if let Some((at, id)) = page.after {
        query = query.filter(dsql::after((note::at, note::id), (at, id)));
    }
    query.load(conn).await
}

#[derive(QueryableByName)]
struct Count {
    #[diesel(sql_type = BigInt)]
    count: i64,
}

/// Notes with `tag`, by Postgres' JSON operators.
async fn count_tagged(conn: &mut Conn, tag: &str) -> QueryResult<i64> {
    let sql = "SELECT COUNT(*) AS count FROM note WHERE note.tags::jsonb ? $1";
    let found: Count = diesel::sql_query(sql)
        .bind::<Text, _>(tag)
        .get_result(conn)
        .await?;
    Ok(found.count)
}

/// The database `DSQL_TEST_DATABASE_URL` names, through a schema of the
/// tour's own, `name`.
fn url(name: &str) -> String {
    let url = std::env::var("DSQL_TEST_DATABASE_URL")
        .expect("DSQL_TEST_DATABASE_URL names a disposable Postgres database");
    let start = if url.contains('?') { '&' } else { '?' };
    format!("{url}{start}max_size=2&options=-c%20search_path%3D{name}")
}

/// A schema: amounts are NUMERIC, added by its own `SUM_DECIMAL`.
fn schema(name: &str) -> String {
    format!(
        "CREATE SCHEMA {name}; CREATE AGGREGATE SUM_DECIMAL(numeric) (SFUNC = numeric_add, STYPE = numeric, INITCOND = '0'); CREATE TABLE note (id TEXT PRIMARY KEY, body TEXT NOT NULL, tags TEXT NOT NULL, at BIGINT NOT NULL, price NUMERIC)"
    )
}

async fn remove(mut conn: dsql::Pooled, name: &str) -> QueryResult<()> {
    conn.batch_execute(&format!("DROP SCHEMA {name} CASCADE"))
        .await
}

#[tokio::main]
async fn main() -> error::Result<()> {
    let name = format!("dsql_tour_{}", std::process::id());
    let url = dsql::Url::parse(&url(&name))?;
    url.validate()?;
    let pool = dsql::Pool::from_url(url).await?;
    let mut conn = pool.conn().await?;

    conn.batch_execute(&schema(&name)).await?;

    // 1. Standalone: `insert` opens its own transaction.
    insert(
        &mut conn,
        vec![
            Note::new("a", "first", &["red"], 1).priced("0.1"),
            Note::new("b", "second", &["red", "blue"], 2).priced("0.2"),
        ],
    )
    .await?;

    // 2. Nested: `insert` inside `begin` joins it; one commit for both.
    begin(&mut conn, async |tx| {
        insert(tx, vec![Note::new("c", "third", &["blue"], 3)]).await?;
        insert(tx, vec![Note::new("d", "fourth", &[], 4)]).await?;
        Ok::<_, error::Error>(())
    })
    .await?;

    // 3. An error rolls everything back, the nested insert too.
    let failed: error::Result<()> = begin(&mut conn, async |tx| {
        insert(tx, vec![Note::new("z", "never kept", &[], 9)]).await?;
        Err(error::Error::aborted("changed my mind"))
    })
    .await;
    assert!(failed.is_err());
    assert!(
        find(&mut conn, &NoteId("z".into())).await?.is_none(),
        "rolled back"
    );

    // 4. One snapshot over several reads.
    let (a, c) = read(&mut conn, async |tx| {
        let a = find(tx, &NoteId("a".into())).await?;
        let c = find(tx, &NoteId("c".into())).await?;
        QueryResult::Ok((a, c))
    })
    .await?;
    println!(
        "read: {:?} and {:?}",
        a.map(|note| note.body),
        c.map(|note| note.tags.0)
    );

    // 5. Keyset pages of 2, as an API pages: a cursor out, the same key back.
    let mut cursor: Option<String> = None;
    loop {
        let page = Page::parse(cursor.as_deref(), Some(2))?;
        let notes = find_page(&mut conn, page).await?;
        println!(
            "page {cursor:?}: {:?}",
            notes.iter().map(|note| &note.id.0).collect::<Vec<_>>()
        );
        cursor = notes.cursor(2);
        if cursor.is_none() {
            break;
        }
    }

    // 6. Raw SQL.
    println!("tagged blue: {}", count_tagged(&mut conn, "blue").await?);

    // 7. Exact amounts: 0.1 + 0.2 is 0.3, not 0.30000000000000004.
    // A connection borrowed for one call, a plain async fn passed as it is.
    let total = dsql::with_conn(&pool, total_price).await?;
    println!("total price: {total}");
    assert_eq!(total, "0.3".parse::<Decimal>()?);

    // 8. A transaction moves across tasks: the futures are `Send`.
    let pool2 = pool.clone();
    tokio::spawn(async move {
        let mut conn = pool2.conn().await?;
        insert(&mut conn, vec![Note::new("e", "from a task", &[], 5)]).await
    })
    .await
    .wrap(error::Kind::Internal)??;
    assert!(find(&mut conn, &NoteId("e".into())).await?.is_some());

    remove(conn, &name).await?;
    println!("done");
    Ok(())
}
