//! Column types stored as text.

use std::fmt::Debug;

use diesel::{
    deserialize::{self, FromSql, FromSqlRow},
    expression::AsExpression,
    serialize::{self, IsNull, Output, ToSql},
    sql_types::Text,
};
use serde::{Serialize, de::DeserializeOwned};

use crate::Backend;

/// Binds `text`, made while binding, as a text value.
///
/// # Errors
///
/// When the text cannot be written.
pub fn write_text(text: String, out: &mut Output<'_, '_, Backend>) -> serialize::Result {
    std::io::Write::write_all(out, text.as_bytes())?;
    Ok(IsNull::No)
}

/// A value stored as JSON text.
#[derive(Clone, Debug, PartialEq, Eq, AsExpression, FromSqlRow)]
#[diesel(sql_type = Text)]
pub struct Json<T>(pub T);

impl<T: Serialize + Debug> ToSql<Text, Backend> for Json<T> {
    fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, Backend>) -> serialize::Result {
        write_text(serde_json::to_string(&self.0)?, out)
    }
}

impl<T: DeserializeOwned> FromSql<Text, Backend> for Json<T> {
    fn from_sql(
        value: <Backend as diesel::backend::Backend>::RawValue<'_>,
    ) -> deserialize::Result<Self> {
        let text = <String as FromSql<Text, Backend>>::from_sql(value)?;
        Ok(Self(serde_json::from_str(&text)?))
    }
}

/// Stores a type as text, by its `Display` and `FromStr`.
/// The type also derives `AsExpression` and `FromSqlRow` with
/// `#[diesel(sql_type = Text)]`:
///
/// ```ignore
/// #[derive(Debug, dsql::diesel::expression::AsExpression, dsql::diesel::deserialize::FromSqlRow)]
/// #[diesel(sql_type = dsql::diesel::sql_types::Text)]
/// struct NoteId(String);
/// dsql::text!(NoteId);
/// ```
#[macro_export]
macro_rules! text {
    ($type:ty) => {
        impl $crate::diesel::serialize::ToSql<$crate::diesel::sql_types::Text, $crate::Backend>
            for $type
        {
            fn to_sql<'b>(
                &'b self,
                out: &mut $crate::diesel::serialize::Output<'b, '_, $crate::Backend>,
            ) -> $crate::diesel::serialize::Result {
                $crate::write_text(::std::string::ToString::to_string(self), out)
            }
        }

        impl $crate::diesel::deserialize::FromSql<$crate::diesel::sql_types::Text, $crate::Backend>
            for $type
        {
            fn from_sql(
                value: <$crate::Backend as $crate::diesel::backend::Backend>::RawValue<'_>,
            ) -> $crate::diesel::deserialize::Result<Self> {
                let text = <::std::string::String as $crate::diesel::deserialize::FromSql<
                    $crate::diesel::sql_types::Text,
                    $crate::Backend,
                >>::from_sql(value)?;
                Ok(text.parse::<$type>()?)
            }
        }
    };
}
