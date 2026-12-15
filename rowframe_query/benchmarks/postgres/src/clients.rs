use std::pin::pin;

use futures_util::TryStreamExt;
use rowframe_query::{
    TypedResponse, query_row,
    rowframe::postgres::{
        BufferPool, PooledPostgresConnection, PooledResponse, PostgresCredentials,
    },
};
use sqlx::{
    Connection, PgConnection, Row,
    postgres::{PgConnectOptions, PgRow, PgSslMode},
};
use tokio::net::TcpStream;
use tokio_postgres::{Client, NoTls, Statement, config::SslMode};

use crate::{Case, Driver, Result};

const SETUP: &str = include_str!("../sql/setup.sql");
const SCALAR: &str = include_str!("../sql/scalar.sql");
const LOOKUP: &str = include_str!("../sql/lookup.sql");
const SCAN: &str = include_str!("../sql/scan.sql");
const UPDATE: &str = include_str!("../sql/update.sql");
const HOST: &str = "127.0.0.1";
const USER: &str = "rowframe_bench";

#[query_row(schema = "sql/schema.sql", queries(
    lookup(id: i64) = file("sql/lookup.sql"),
    scan(id: i64) = file("sql/scan.sql"),
    update(id: i64) = file("sql/update.sql"),
))]
struct Sample;

#[query_row(scalar, schema = "sql/schema.sql", queries(
    score(id: i64) -> one = file("sql/scalar.sql"),
))]
struct Scores;

impl Sample<'_> {
    fn checksum(&self) -> i64 {
        self.id
            + self.score
            + self.active as i64
            + self.label.len() as i64
            + self.label.as_bytes()[0] as i64
            + self.payload.len() as i64
            + self.payload[15] as i64
    }
}

fn sqlx_row(row: &PgRow) -> Result<i64> {
    Ok(Sample {
        id: row.try_get(0)?,
        score: row.try_get(1)?,
        label: row.try_get(2)?,
        active: row.try_get(3)?,
        payload: row.try_get(4)?,
    }
    .checksum())
}

fn tokio_row(row: &tokio_postgres::Row) -> Result<i64> {
    Ok(Sample {
        id: row.try_get(0)?,
        score: row.try_get(1)?,
        label: row.try_get(2)?,
        active: row.try_get(3)?,
        payload: row.try_get(4)?,
    }
    .checksum())
}

type Samples = TypedResponse<PooledResponse<'static>, Sample<'static>>;

pub struct Rowframe {
    db: PooledPostgresConnection<TcpStream>,
    saved: Samples,
}

impl Rowframe {
    pub async fn connect(port: u16, password: &str) -> Result<Self> {
        let credentials = PostgresCredentials {
            user: USER,
            database: USER,
            password: Some(password.as_bytes()),
        };
        let mut db = PooledPostgresConnection::connect_tcp(
            (HOST, port),
            credentials,
            BufferPool::new(1, 128 * 1024),
        )
        .await?;
        db.batch_execute(SETUP).await?;
        let saved = Sample::scan(&mut db, 1).await?;
        Ok(Self { db, saved })
    }
}

fn sum_samples(rows: &Samples) -> Result<i64> {
    let mut sum = 0;
    for row in rows.rows() {
        sum += row?.checksum();
    }
    Ok(sum)
}

impl Driver for Rowframe {
    const NAME: &str = "rowframe";
    async fn run(&mut self, case: Case, key: i64) -> Result<i64> {
        Ok(match case {
            Case::Scalar => Scores::score(&mut self.db, key).await?,
            Case::Lookup => Sample::lookup(&mut self.db, key)
                .await?
                .unwrap()
                .project()?
                .checksum(),
            // This API lends rows from a fully buffered response in both cases.
            Case::Scan | Case::Consume => sum_samples(&Sample::scan(&mut self.db, key).await?)?,
            Case::Decode => sum_samples(&self.saved)?,
            Case::Update => Sample::update(&mut self.db, key).await?.rows_affected() as i64,
        })
    }
}

pub struct Sqlx {
    db: PgConnection,
    saved: Vec<PgRow>,
}

impl Sqlx {
    pub async fn connect(port: u16, password: &str) -> Result<Self> {
        let options = PgConnectOptions::new()
            .host(HOST)
            .port(port)
            .username(USER)
            .password(password)
            .database(USER)
            .ssl_mode(PgSslMode::Disable);
        let mut db = PgConnection::connect_with(&options).await?;
        sqlx::raw_sql(SETUP).execute(&mut db).await?;
        let saved = sqlx::query(SCAN).bind(1_i64).fetch_all(&mut db).await?;
        Ok(Self { db, saved })
    }
}

impl Driver for Sqlx {
    const NAME: &str = "sqlx";
    async fn run(&mut self, case: Case, key: i64) -> Result<i64> {
        let db = &mut self.db;
        match case {
            Case::Scalar => Ok(sqlx::query_scalar(SCALAR).bind(key).fetch_one(db).await?),
            Case::Lookup => sqlx_row(&sqlx::query(LOOKUP).bind(key).fetch_one(db).await?),
            Case::Scan => sqlx::query(SCAN)
                .bind(key)
                .fetch_all(db)
                .await?
                .iter()
                .map(sqlx_row)
                .sum(),
            Case::Consume => {
                let mut rows = sqlx::query(SCAN).bind(key).fetch(db);
                let mut sum = 0;
                while let Some(row) = rows.try_next().await? {
                    sum += sqlx_row(&row)?;
                }
                Ok(sum)
            }
            Case::Decode => self.saved.iter().map(sqlx_row).sum(),
            Case::Update => Ok(sqlx::query(UPDATE)
                .bind(key)
                .execute(db)
                .await?
                .rows_affected() as i64),
        }
    }
}

pub struct Tokio {
    db: Client,
    scalar: Statement,
    lookup: Statement,
    scan: Statement,
    update: Statement,
    saved: Vec<tokio_postgres::Row>,
}

impl Tokio {
    pub async fn connect(port: u16, password: &str) -> Result<Self> {
        let (db, connection) = tokio_postgres::Config::new()
            .host(HOST)
            .port(port)
            .user(USER)
            .password(password)
            .dbname(USER)
            .ssl_mode(SslMode::Disable)
            .connect(NoTls)
            .await?;
        tokio::spawn(async move {
            connection.await.expect("PostgreSQL connection");
        });
        db.batch_execute(SETUP).await?;
        let scalar = db.prepare(SCALAR).await?;
        let lookup = db.prepare(LOOKUP).await?;
        let scan = db.prepare(SCAN).await?;
        let update = db.prepare(UPDATE).await?;
        let saved = db.query(&scan, &[&1_i64]).await?;
        Ok(Self {
            db,
            scalar,
            lookup,
            scan,
            update,
            saved,
        })
    }
}

impl Driver for Tokio {
    const NAME: &str = "tokio-postgres";
    async fn run(&mut self, case: Case, key: i64) -> Result<i64> {
        let db = &self.db;
        match case {
            Case::Scalar => Ok(db.query_one_scalar(&self.scalar, &[&key]).await?),
            Case::Lookup => tokio_row(&db.query_one(&self.lookup, &[&key]).await?),
            Case::Scan => db
                .query(&self.scan, &[&key])
                .await?
                .iter()
                .map(tokio_row)
                .sum(),
            Case::Consume => {
                let mut rows = pin!(db.query_raw(&self.scan, [&key]).await?);
                let mut sum = 0;
                while let Some(row) = rows.try_next().await? {
                    sum += tokio_row(&row)?;
                }
                Ok(sum)
            }
            Case::Decode => self.saved.iter().map(tokio_row).sum(),
            Case::Update => Ok(db.execute(&self.update, &[&key]).await? as i64),
        }
    }
}
