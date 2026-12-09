use crate::{Error, FromSql, Row};

pub(super) fn first_value<T: for<'row> FromSql<'row>>(row: Row<'_>) -> Result<T, Error> {
    T::from_sql(
        row.fields()
            .next()
            .ok_or(Error::Protocol("missing query column"))??,
    )
}

// Both PostgreSQL connection types use the same prepared queries. The pooled
// connection can release its receive buffer into an owned response.
macro_rules! typed_queries {
    ($response:ty $(, $detach:ident)?) => {
        /// Execute a statement and retain the rows for lazy projection.
        pub async fn query_typed<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<$crate::TypedResponse<$response, T>, Error> {
            let response = self.query_cached(sql, params).await? $(.$detach()?)?;
            Ok($crate::RowSource::into_typed(response))
        }

        /// Retain at most one row. Multiple rows return [`Error::TooManyRows`].
        pub async fn query_optional<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<Option<$crate::SingleRow<$response, T>>, Error> {
            self.query_typed(sql, params).await?.into_single_row()
        }

        /// Retain exactly one row for projection.
        pub async fn query_one<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<$crate::SingleRow<$response, T>, Error> {
            self.query_optional(sql, params).await?.ok_or(Error::NoRows)
        }

        /// Decode the first column of every row.
        pub async fn query_values<T: for<'row> FromSql<'row>>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<Vec<T>, Error> {
            let response = self.query_cached(sql, params).await?;
            $crate::RowSource::rows(&response)
                .map($crate::postgres::typed_query::first_value)
                .collect()
        }

        /// Decode the first column of the first row, if present.
        pub async fn query_optional_value<T: for<'row> FromSql<'row>>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<Option<T>, Error> {
            let response = self.query_cached(sql, params).await?;
            $crate::RowSource::rows(&response)
                .next()
                .map($crate::postgres::typed_query::first_value)
                .transpose()
        }

        /// Decode the first column of the first row, returning [`Error::NoRows`] if absent.
        pub async fn query_value<T: for<'row> FromSql<'row>>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<T, Error> {
            self.query_optional_value(sql, params).await?.ok_or(Error::NoRows)
        }

        /// Execute a statement and return its affected-row count.
        pub async fn execute_count(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<u64, Error> {
            Ok(self.execute_cached(sql, params).await?.rows_affected())
        }
    };
}

pub(super) use typed_queries;
