//! Keyset paging: a page is the rows after a key, never an `OFFSET`. A key
//! goes out as a cursor ([`Cursor::encode`]) and comes back as the same key
//! ([`Cursor::decode`]).

use std::fmt;

use diesel::{
    dsl,
    expression::AsExpression,
    prelude::*,
    sql_types::{Bool, SqlType},
};

/// Rows a page holds when a request names none.
pub const DEFAULT_LIMIT: i64 = 100;

/// Rows a page holds at most.
pub const MAX_LIMIT: i64 = 500;

/// A page key as a cursor: `encode` writes it, `decode` reads it back.
/// Built in: text, integers, and tuples of up to four, written `a:b:..`
/// (only the last part may hold a `:`).
pub trait Cursor: Sized {
    /// The cursor text.
    fn encode(&self) -> String;

    /// The key `text` names; `None` when it names none.
    fn decode(text: &str) -> Option<Self>;
}

impl Cursor for String {
    fn encode(&self) -> String {
        self.clone()
    }

    fn decode(text: &str) -> Option<Self> {
        Some(text.to_owned())
    }
}

impl Cursor for i64 {
    fn encode(&self) -> String {
        self.to_string()
    }

    fn decode(text: &str) -> Option<Self> {
        text.parse().ok()
    }
}

macro_rules! tuple_cursor {
    ($count:literal: $($part:ident),+) => {
        impl<$($part: Cursor),+> Cursor for ($($part,)+) {
            #[allow(non_snake_case, reason = "one binding per part, named by its type")]
            fn encode(&self) -> String {
                let ($($part,)+) = self;
                [$($part.encode()),+].join(":")
            }

            fn decode(text: &str) -> Option<Self> {
                let mut parts = text.splitn($count, ':');
                Some(($($part::decode(parts.next()?)?,)+))
            }
        }
    };
}

tuple_cursor!(2: A, B);
tuple_cursor!(3: A, B, C);
tuple_cursor!(4: A, B, C, D);

/// What a list query reads: at most `limit` rows after key `after` in the
/// list's order (from the first when `None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<K> {
    /// The last key of the page before; `None`: the first page.
    pub after: Option<K>,
    /// Rows at most, 1 to [`MAX_LIMIT`].
    pub limit: i64,
}

impl<K: Cursor> Page<K> {
    /// The page a request asks for: `cursor` (the previous page's
    /// [`Paged::cursor`]; `None` for the first) and `limit` (default
    /// [`DEFAULT_LIMIT`]).
    ///
    /// # Errors
    ///
    /// A limit outside 1 to [`MAX_LIMIT`], or a cursor naming no key.
    pub fn parse(cursor: Option<&str>, limit: Option<i64>) -> Result<Self, PageError> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        error::ensure!((1..=MAX_LIMIT).contains(&limit), PageError::Limit);
        let after = cursor
            .map(|cursor| K::decode(cursor).ok_or(PageError::Cursor))
            .transpose()?;
        Ok(Self { after, limit })
    }
}

/// Why [`Page::parse`] refused a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    /// The limit is outside 1 to [`MAX_LIMIT`].
    Limit,
    /// The cursor names no key.
    Cursor,
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit => write!(f, "limit must be between 1 and {MAX_LIMIT}"),
            Self::Cursor => f.write_str("cursor is invalid"),
        }
    }
}

impl std::error::Error for PageError {}

/// Invalid argument, the field `limit` or `cursor` failing.
impl error::Classify for PageError {
    fn kind(&self) -> error::Kind {
        error::Kind::InvalidArgument
    }

    fn details(&self) -> error::Details {
        let field = match self {
            Self::Limit => "limit",
            Self::Cursor => "cursor",
        };
        error::Details {
            fields: vec![error::Field {
                field: field.to_owned(),
                message: self.to_string(),
            }],
            ..error::Details::default()
        }
    }
}

/// An item of a keyset-paged list: its key in the list's order.
pub trait Keyed {
    /// The key, as a cursor names it.
    type Key: Cursor;

    /// The item's key.
    fn key(&self) -> Self::Key;
}

/// A text's key is itself (a list of tags, say).
impl Keyed for String {
    type Key = Self;

    fn key(&self) -> Self {
        self.clone()
    }
}

/// A page of keyed items: the cursor of the next page.
pub trait Paged {
    /// The next page's cursor: the last item's key, `None` unless the page
    /// is full (`limit` items).
    fn cursor(&self, limit: i64) -> Option<String>;
}

impl<T: Keyed> Paged for [T] {
    fn cursor(&self, limit: i64) -> Option<String> {
        (i64::try_from(self.len()) == Ok(limit))
            .then(|| self.last().map(|last| last.key().encode()))
            .flatten()
    }
}

/// [`after`]'s filter.
pub type After<A, B, X, Y> = dsl::Or<dsl::Gt<A, X>, dsl::And<dsl::Eq<A, X>, dsl::Gt<B, Y>>>;

/// [`before`]'s filter.
pub type Before<A, B, X, Y> = dsl::Or<dsl::Lt<A, X>, dsl::And<dsl::Eq<A, X>, dsl::Lt<B, Y>>>;

/// The rows after key `(x, y)` in ascending `(a, b)` order:
/// `a > x OR (a = x AND b > y)`, the tuple comparison `(a, b) > (x, y)`.
pub fn after<A, B, X, Y>(columns: (A, B), key: (X, Y)) -> After<A, B, X, Y>
where
    A: ExpressionMethods + Clone,
    A::SqlType: SqlType,
    B: ExpressionMethods,
    B::SqlType: SqlType,
    X: AsExpression<A::SqlType> + Clone,
    Y: AsExpression<B::SqlType>,
    dsl::Gt<A, X>: Expression<SqlType = Bool>,
    dsl::Eq<A, X>: Expression<SqlType = Bool>,
    dsl::Gt<B, Y>: Expression<SqlType = Bool>,
    dsl::And<dsl::Eq<A, X>, dsl::Gt<B, Y>>: Expression<SqlType = Bool>,
{
    let ((a, b), (x, y)) = (columns, key);
    a.clone().gt(x.clone()).or(a.eq(x).and(b.gt(y)))
}

/// The rows after key `(x, y)` in descending `(a, b)` order (latest
/// first): `a < x OR (a = x AND b < y)`.
pub fn before<A, B, X, Y>(columns: (A, B), key: (X, Y)) -> Before<A, B, X, Y>
where
    A: ExpressionMethods + Clone,
    A::SqlType: SqlType,
    B: ExpressionMethods,
    B::SqlType: SqlType,
    X: AsExpression<A::SqlType> + Clone,
    Y: AsExpression<B::SqlType>,
    dsl::Lt<A, X>: Expression<SqlType = Bool>,
    dsl::Eq<A, X>: Expression<SqlType = Bool>,
    dsl::Lt<B, Y>: Expression<SqlType = Bool>,
    dsl::And<dsl::Eq<A, X>, dsl::Lt<B, Y>>: Expression<SqlType = Bool>,
{
    let ((a, b), (x, y)) = (columns, key);
    a.clone().lt(x.clone()).or(a.eq(x).and(b.lt(y)))
}

#[cfg(test)]
mod tests {
    use super::{Cursor, Keyed, Page, PageError, Paged};

    #[test]
    fn a_key_round_trips_through_its_cursor() {
        let key = (7_i64, 2_i64, 0_i64, "tx:with:colons".to_owned());
        assert_eq!(key.encode(), "7:2:0:tx:with:colons");
        assert_eq!(Cursor::decode(&key.encode()), Some(key));
        assert_eq!(<(i64, i64)>::decode("1:x"), None);
    }

    #[test]
    fn a_request_is_checked() {
        let first = Page::<i64>::parse(None, None).unwrap();
        assert_eq!((first.after, first.limit), (None, 100));
        assert_eq!(
            Page::<i64>::parse(Some("9"), Some(5)).unwrap().after,
            Some(9)
        );
        assert_eq!(Page::<i64>::parse(Some("x"), None), Err(PageError::Cursor));
        assert_eq!(Page::<i64>::parse(None, Some(501)), Err(PageError::Limit));
        assert_eq!(Page::<i64>::parse(None, Some(0)), Err(PageError::Limit));
    }

    #[test]
    fn only_a_full_page_has_a_next() {
        struct Row(i64);
        impl Keyed for Row {
            type Key = i64;
            fn key(&self) -> i64 {
                self.0
            }
        }
        assert_eq!([Row(1), Row(2)].cursor(2), Some("2".to_owned()));
        assert_eq!([Row(1)].cursor(2), None);
    }
}
