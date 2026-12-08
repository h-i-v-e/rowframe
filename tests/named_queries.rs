use rowframe_query::{QueryExecutor, query_row};

struct MembershipArgs<'a> {
    email: &'a str,
    display_name: Option<&'a str>,
    tenant_id: i64,
    _audit: &'a str,
}

#[query_row(
    schema = "tests/fixtures/named_schema.sql",
    fragments(
        FIND_MEMBERSHIP = file("tests/fixtures/named_membership.sql"),
        FIND_SQLITE = "SELECT tenant_id, email, display_name FROM account_membership
            WHERE email = :email AND tenant_id = :tenant_id",
        MATCHING_NAME = " AND (:display_name IS NULL OR display_name = :display_name)",
    ),
    queries(
        insert(args: &MembershipArgs<'_>) = "INSERT INTO account_membership (tenant_id, email, display_name)
            VALUES (:tenant_id, :email, :display_name)
            RETURNING tenant_id, email, display_name",
        find(args: &MembershipArgs<'_>) = FIND_MEMBERSHIP,
        find_matching_name(args: &MembershipArgs<'_>) = concat!(FIND_MEMBERSHIP, MATCHING_NAME),
    ),
    sqlite_queries(
        find = concat!(FIND_SQLITE, " AND tenant_id = :tenant_id"),
        find_matching_name = concat!(FIND_SQLITE, MATCHING_NAME),
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct Membership;

async fn exercise(db: &mut impl QueryExecutor) {
    let args = MembershipArgs {
        email: "ada@example.test",
        display_name: None,
        tenant_id: 42,
        _audit: "extra field",
    };
    assert!(Membership::find(db, &args).await.unwrap().is_none());

    {
        let inserted = Membership::insert(db, &args).await.unwrap();
        assert_eq!(inserted.rows().next().unwrap().unwrap().tenant_id, 42);
    }

    {
        let found = {
            let transient_email = String::from(args.email);
            let args = MembershipArgs {
                email: &transient_email,
                ..args
            };
            Membership::find(db, &args).await.unwrap().unwrap()
        };
        assert_eq!(
            found.project().unwrap(),
            Membership {
                tenant_id: 42,
                email: "ada@example.test",
                display_name: None,
            }
        );
    }

    assert!(
        Membership::find_matching_name(db, &args)
            .await
            .unwrap()
            .is_some()
    );
    let wrong = MembershipArgs {
        display_name: Some("Grace"),
        ..args
    };
    assert!(
        Membership::find_matching_name(db, &wrong)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_named_struct_parameters() {
    use rowframe::postgres::{AsyncPostgresConnection, PostgresCredentials};

    let address = std::env::var("ROWFRAME_QUERY_TEST_PG_ADDR").unwrap();
    let password = std::env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.as_deref().map(str::as_bytes),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut buffer = Vec::new();
            let mut db =
                AsyncPostgresConnection::connect_tcp(address.as_str(), credentials, &mut buffer)
                    .await
                    .unwrap();
            let schema = include_str!("fixtures/named_schema.sql").replacen(
                "CREATE TABLE",
                "CREATE TEMP TABLE",
                1,
            );
            let _ = db.query(&schema, &[]).await.unwrap();
            exercise(&mut db).await;
        });
}

#[cfg(feature = "sqlite-test")]
#[test]
fn sqlite_named_struct_parameters_and_reordered_overrides() {
    use rowframe::{Connection, sqlite::SqliteConnection};

    let mut buffer = Vec::new();
    let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let _ = db
        .query(include_str!("fixtures/named_schema.sql"), &[])
        .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(exercise(&mut db));
}

#[cfg(feature = "sqlite-async")]
#[test]
fn async_sqlite_named_struct_parameters_and_reordered_overrides() {
    use rowframe::sqlite::AsyncSqliteConnection;

    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
            db.batch_execute(include_str!("fixtures/named_schema.sql"))
                .await
                .unwrap();
            exercise(&mut db).await;
        });
}
