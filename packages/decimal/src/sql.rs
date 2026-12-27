//! [`Decimal`](crate::Decimal) as a diesel column type (feature `diesel`):
//! Postgres' `NUMERIC`, exact.

use diesel::{
    deserialize::{self, FromSql},
    pg::{Pg, PgTypeMetadata, PgValue},
    serialize::{self, Output, ToSql},
    sql_types::{HasSqlType, Numeric},
};

/// An exact amount column; its Rust value is [`crate::Decimal`].
#[derive(
    Clone, Copy, Debug, Default, diesel::sql_types::SqlType, diesel::query_builder::QueryId,
)]
pub struct Amount;

impl HasSqlType<Amount> for Pg {
    fn metadata(lookup: &mut Self::MetadataLookup) -> PgTypeMetadata {
        <Self as HasSqlType<Numeric>>::metadata(lookup)
    }
}

impl ToSql<Amount, Pg> for crate::Decimal {
    fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, Pg>) -> serialize::Result {
        <bigdecimal::BigDecimal as ToSql<Numeric, Pg>>::to_sql(&self.0, &mut out.reborrow())
    }
}

impl FromSql<Amount, Pg> for crate::Decimal {
    fn from_sql(value: PgValue<'_>) -> deserialize::Result<Self> {
        let numeric = <bigdecimal::BigDecimal as FromSql<Numeric, Pg>>::from_sql(value)?;
        Ok(numeric.to_plain_string().parse()?)
    }
}
