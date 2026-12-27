//! Exact amounts: the column type is `decimal`'s own ([`sql_types::Amount`],
//! `NUMERIC`; its Rust value `decimal::Decimal`), as only it may give `Decimal`
//! its diesel traits. `dsql` adds [`sum_decimal`].

/// SQL types `dsql` brings.
pub mod sql_types {
    pub use decimal::sql::Amount;
}

diesel::define_sql_function! {
    /// The exact sum of `amount`, nulls skipped; `0` over no row. The schema
    /// creates it:
    /// `CREATE AGGREGATE SUM_DECIMAL(numeric) (SFUNC = numeric_add, STYPE = numeric, INITCOND = '0')`.
    #[aggregate]
    #[sql_name = "SUM_DECIMAL"]
    fn sum_decimal(amount: diesel::sql_types::Nullable<decimal::sql::Amount>) -> decimal::sql::Amount;
}
