//! A database error by kind: a missing row is not found, a unique violation
//! already exists, a foreign key violation a failed precondition, a check or
//! a missing value an invalid argument, a busy or lost store unavailable, a
//! lost race aborted; anything else internal. The database's own words stay
//! in the cause, never in the message; a violated constraint is named in the
//! details: metadata `constraint` and, when it is about columns, the first as the failed field.

use diesel::result::{DatabaseErrorInformation, DatabaseErrorKind, Error as DieselError};

use crate::{Error, Kind};

impl From<DieselError> for Error {
    fn from(error: DieselError) -> Self {
        let (kind, message) = match &error {
            DieselError::NotFound => (Kind::NotFound, "not found"),
            DieselError::DatabaseError(kind, info) => match kind {
                DatabaseErrorKind::UniqueViolation => (Kind::AlreadyExists, "already exists"),
                DatabaseErrorKind::ForeignKeyViolation => {
                    (Kind::FailedPrecondition, "refers to a missing or kept row")
                }
                DatabaseErrorKind::CheckViolation | DatabaseErrorKind::NotNullViolation => {
                    (Kind::InvalidArgument, "a value failed its check")
                }
                DatabaseErrorKind::SerializationFailure => {
                    (Kind::Aborted, "a concurrent change won; try again")
                }
                DatabaseErrorKind::ClosedConnection => (Kind::Unavailable, "the store is down"),
                _ if is_busy(info.message()) => (Kind::Unavailable, "the store is busy"),
                _ if is_refused(info.message()) => {
                    (Kind::InvalidArgument, "a value the store cannot hold")
                }
                _ => (Kind::Internal, "the store failed"),
            },
            _ => (Kind::Internal, "the store failed"),
        };
        let mut out = Self::new(kind, message);
        if let DieselError::DatabaseError(_, info) = &error {
            let (constraint, column) = violated(info.as_ref());
            if let Some(constraint) = constraint {
                out = out.with("constraint", constraint);
            }
            if let Some(column) = column {
                out = out.field(column, message);
            }
        }
        out.caused_by(error)
    }
}

/// The constraint a database error names, and its first column (a key's
/// columns are in its detail, `Key (id)=(…)`).
fn violated(info: &dyn DatabaseErrorInformation) -> (Option<String>, Option<String>) {
    let column = info.column_name().map(str::to_owned).or_else(|| {
        let detail = info.details()?;
        let keys = detail.strip_prefix("Key (")?.split(")=").next()?;
        keys.split(',').next().map(|key| key.trim().to_owned())
    });
    (info.constraint_name().map(str::to_owned), column)
}

/// Whether another writer is in the way: a lock's timeout, or a deadlock.
fn is_busy(message: &str) -> bool {
    message.contains("lock timeout") || message.contains("deadlock detected")
}

/// Whether Postgres cannot hold a value: a text with a NUL, or one too long
/// for its index.
fn is_refused(message: &str) -> bool {
    message.contains("invalid byte sequence for encoding")
        || (message.contains("index row size") && message.contains("exceeds"))
}

#[cfg(test)]
mod tests {
    use diesel::result::DatabaseErrorInformation;

    use super::*;

    struct Info(&'static str, Option<&'static str>, Option<&'static str>);

    impl DatabaseErrorInformation for Info {
        fn message(&self) -> &str {
            self.0
        }
        fn details(&self) -> Option<&str> {
            self.2
        }
        fn hint(&self) -> Option<&str> {
            None
        }
        fn table_name(&self) -> Option<&str> {
            None
        }
        fn column_name(&self) -> Option<&str> {
            None
        }
        fn constraint_name(&self) -> Option<&str> {
            self.1
        }
        fn statement_position(&self) -> Option<i32> {
            None
        }
    }

    fn database(kind: DatabaseErrorKind, message: &'static str) -> Error {
        DieselError::DatabaseError(kind, Box::new(Info(message, None, None))).into()
    }

    #[test]
    fn each_database_error_has_its_kind_and_keeps_its_cause() {
        assert_eq!(Error::from(DieselError::NotFound).kind, Kind::NotFound);
        let taken = database(DatabaseErrorKind::UniqueViolation, "duplicate key");
        assert_eq!(taken.kind, Kind::AlreadyExists);
        assert_eq!(taken.message, "already exists");
        assert_eq!(format!("{taken:#}"), "already exists: duplicate key");
        assert!(taken.details.is_empty());
        let missing = database(DatabaseErrorKind::ForeignKeyViolation, "FOREIGN KEY");
        assert_eq!(missing.kind, Kind::FailedPrecondition);
        for waited in [
            "canceling statement due to lock timeout",
            "deadlock detected",
        ] {
            let waited = database(DatabaseErrorKind::Unknown, waited);
            assert_eq!(waited.kind, Kind::Unavailable);
        }
        for refused in [
            "invalid byte sequence for encoding \"UTF8\": 0x00",
            "index row size 4072 exceeds btree version 4 maximum 2704 for index \"x\"",
        ] {
            let refused = database(DatabaseErrorKind::Unknown, refused);
            assert_eq!(refused.kind, Kind::InvalidArgument);
        }
        let other = database(DatabaseErrorKind::Unknown, "relation \"x\" does not exist");
        assert_eq!(other.kind, Kind::Internal);
    }

    #[test]
    fn a_violated_constraint_is_named_with_its_first_column() {
        let taken: Error = DieselError::DatabaseError(
            DatabaseErrorKind::UniqueViolation,
            Box::new(Info(
                "duplicate key value violates unique constraint \"trigger_pkey\"",
                Some("trigger_pkey"),
                Some("Key (id, seq)=(t1, 2) already exists."),
            )),
        )
        .into();
        assert_eq!(taken.details.metadata["constraint"], "trigger_pkey");
        assert_eq!(taken.details.fields[0].field, "id");
    }
}
