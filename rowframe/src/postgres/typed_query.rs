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
        ///
        /// This uses the prepared statement cache. A successful call has
        /// received the result, but field errors can still occur during
        /// [`TypedResponse::rows`](crate::TypedResponse::rows).
        pub async fn query_typed<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<$crate::TypedResponse<$response, T>, Error> {
            let response = self.query_cached(sql, params).await? $(.$detach()?)?;
            Ok($crate::RowSource::into_typed(response))
        }

        /// Retain at most one row. Multiple rows return [`Error::TooManyRows`].
        ///
        /// An empty result returns `Ok(None)`. Call [`crate::SingleRow::project`]
        /// on a present row to run the decoder and borrow its fields.
        pub async fn query_optional<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<Option<$crate::SingleRow<$response, T>>, Error> {
            self.query_typed(sql, params).await?.into_single_row()
        }

        /// Retain exactly one row for projection.
        ///
        /// # Errors
        ///
        /// Returns [`Error::NoRows`] for an empty result or [`Error::TooManyRows`]
        /// for a second row. Decoding happens later in [`crate::SingleRow::project`].
        pub async fn query_one<T: $crate::FromRow>(
            &mut self,
            sql: &'static str,
            params: &[&(dyn ToSql + Sync)],
        ) -> Result<$crate::SingleRow<$response, T>, Error> {
            self.query_optional(sql, params).await?.ok_or(Error::NoRows)
        }

        /// Decode the first column of every row.
        ///
        /// Collects owned values in response order. Use [`Self::query_typed`]
        /// to iterate lazily or borrow text and bytes.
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
        ///
        /// Additional rows and columns are ignored. Use [`Self::query_scalar_optional`]
        /// when extra rows or columns should be errors.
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
        ///
        /// Additional rows and columns are ignored. Use [`Self::query_scalar`]
        /// when the SQL must return exactly one row with one column.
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
