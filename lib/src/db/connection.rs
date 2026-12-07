use either::Either;
use futures_util::{future::BoxFuture, stream::BoxStream};
use ref_cast::RefCast;
use sqlx::{
    Error, Execute, Executor, SqlStr, Sqlite,
    sqlite::{SqliteConnection, SqliteQueryResult, SqliteRow, SqliteStatement, SqliteTypeInfo},
};

/// Database connection
#[derive(Debug, RefCast)]
#[repr(transparent)]
pub struct Connection(pub(super) SqliteConnection);

impl<'c> Executor<'c> for &'c mut Connection {
    type Database = Sqlite;

    fn fetch_many<'e, 'q, E>(
        self,
        query: E,
    ) -> BoxStream<'e, Result<Either<SqliteQueryResult, SqliteRow>, Error>>
    where
        'q: 'e,
        'c: 'e,
        E: Execute<'q, Sqlite> + 'q,
    {
        self.0.fetch_many(query)
    }

    fn fetch_optional<'e, 'q, E>(self, query: E) -> BoxFuture<'e, Result<Option<SqliteRow>, Error>>
    where
        'q: 'e,
        'c: 'e,
        E: Execute<'q, Sqlite> + 'q,
    {
        self.0.fetch_optional(query)
    }

    fn prepare_with<'e>(
        self,
        sql: SqlStr,
        parameters: &'e [SqliteTypeInfo],
    ) -> BoxFuture<'e, Result<SqliteStatement, Error>>
    where
        'c: 'e,
    {
        self.0.prepare_with(sql, parameters)
    }
}
