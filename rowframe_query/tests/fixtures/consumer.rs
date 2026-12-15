use rf::{Error, QueryExecutor, SingleRow, query_row};

#[query_row(
    queries(
        all = "SELECT id, email, display_name FROM account ORDER BY id",
        by_id(id: i64) = file("db/by_id.sql"),
    ),
    omit_null = only(display_name, email),
    rename = all(camelCase, email => "email_address"),
)]
pub struct Account;

pub fn field_types(account: Account<'_>) -> (i64, &str, Option<&str>) {
    (account.id, account.email, account.display_name)
}

pub async fn lookup<C: QueryExecutor>(
    db: &mut C,
) -> Result<Option<SingleRow<C::Response<'_>, Account<'static>>>, Error> {
    Account::by_id(db, 42).await
}

pub struct NamedLookup {
    pub id: i64,
}

#[query_row(queries(
    by_id(id: i64) = "SELECT id FROM account WHERE id = $1",
    named_by_id(args: &NamedLookup) = file("db/named_by_id.sql"),
))]
pub struct AccountId;

pub async fn lookup_id<C: QueryExecutor>(db: &mut C) -> Result<Option<AccountId>, Error> {
    AccountId::by_id(db, 42).await
}

pub async fn lookup_named_id<C: QueryExecutor>(
    db: &mut C,
    args: &NamedLookup,
) -> Result<Option<AccountId>, Error> {
    AccountId::named_by_id(db, args).await
}

#[query_row(queries(
    all = "SELECT email FROM account",
    matched = "SELECT matched.email FROM account LEFT JOIN account AS matched ON matched.id = account.id",
))]
pub struct AccountEmail;

pub fn joined_field_type(account: AccountEmail<'_>) -> Option<&str> {
    account.email
}

#[query_row(
    queries(all = "SELECT display_name AS \"type\" FROM account"),
    omit_null = only(r#type),
    rename = only(r#type => "kind"),
)]
pub struct AccountType;

pub fn raw_field_type(account: AccountType<'_>) -> Option<&str> {
    account.r#type
}

#[cfg(any(feature = "json-output", feature = "probe-json"))]
pub fn serialize_results(
    many: &rf::TypedResponse<rf::Response<'_>, Account<'static>>,
    borrowed: &Option<SingleRow<rf::Response<'_>, Account<'static>>>,
    owned: &Option<AccountId>,
) -> serde_json::Result<[String; 3]> {
    Ok([
        serde_json::to_string(many)?,
        serde_json::to_string(borrowed)?,
        serde_json::to_string(owned)?,
    ])
}
