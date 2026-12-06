use rowframe_query::query_row;

#[query_row(queries(
    all = "SELECT id, email, display_name FROM account ORDER BY id",
    by_id(id: i64) = file("db/by_id.sql"),
))]
pub struct Account;

pub fn field_types(account: Account<'_>) -> (i64, &str, Option<&str>) {
    (account.id, account.email, account.display_name)
}

#[query_row(queries(
    all = "SELECT email FROM account",
    matched = "SELECT matched.email FROM account LEFT JOIN account AS matched ON matched.id = account.id",
))]
pub struct AccountEmail;

pub fn joined_field_type(account: AccountEmail<'_>) -> Option<&str> {
    account.email
}
