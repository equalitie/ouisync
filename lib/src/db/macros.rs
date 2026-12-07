/// Implement `sqlx::Executor` for the given type by delegating it to the `Deref` target.
macro_rules! impl_executor_by_deref {
    ($type:ty) => {
        impl<'c> sqlx::Executor<'c> for &'c mut $type {
            type Database = sqlx::Sqlite;

            fn fetch_many<'e, 'q, E>(
                self,
                query: E,
            ) -> futures_util::stream::BoxStream<
                'e,
                Result<
                    either::Either<sqlx::sqlite::SqliteQueryResult, sqlx::sqlite::SqliteRow>,
                    sqlx::Error,
                >,
            >
            where
                'q: 'e,
                'c: 'e,
                E: sqlx::Execute<'q, sqlx::Sqlite> + 'q,
            {
                (&mut **self).fetch_many(query)
            }

            fn fetch_optional<'e, 'q, E>(
                self,
                query: E,
            ) -> futures_util::future::BoxFuture<
                'e,
                Result<Option<sqlx::sqlite::SqliteRow>, sqlx::Error>,
            >
            where
                'q: 'e,
                'c: 'e,
                E: sqlx::Execute<'q, sqlx::Sqlite> + 'q,
            {
                (&mut **self).fetch_optional(query)
            }

            fn prepare_with<'e>(
                self,
                sql: sqlx::SqlStr,
                parameters: &'e [sqlx::sqlite::SqliteTypeInfo],
            ) -> futures_util::future::BoxFuture<
                'e,
                Result<sqlx::sqlite::SqliteStatement, sqlx::Error>,
            >
            where
                'c: 'e,
            {
                (&mut **self).prepare_with(sql, parameters)
            }
        }
    };
}
