use super::*;
use crate::{ORDERS, cpu_ns};
use futures_util::future::try_join_all;
use rowframe_query::{
    RowSource,
    rowframe::postgres::{PooledPostgresStatement, PostgresPipeline},
};
use std::{num::NonZeroU32, time::Instant};

const WIDTH: usize = 16;
const LANES: usize = 4;
const LOOKUPS: usize = 640;
const SCANS: usize = 40;
type Group = [(i64, i64); WIDTH];
type Prepared<'a> = PooledPostgresStatement<'a, 'static, PostgresStream>;

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Serial,
    Pipeline,
    Array,
    Prepared,
}

impl Method {
    const ALL: [Self; 4] = [Self::Serial, Self::Pipeline, Self::Array, Self::Prepared];

    fn name(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Pipeline => "pipeline",
            Self::Array => "array",
            Self::Prepared => "prepared",
        }
    }
}

fn key(index: usize, round: usize) -> i64 {
    1 + ((index * 127 + round * 997) % 7168) as i64
}

struct Measurement {
    wall: u128,
    cpu: u64,
    p95: u128,
    first: Option<u128>,
    checksum: i64,
}

impl Measurement {
    fn finish(start: Instant, cpu: u64, latencies: &mut [u128], checksum: i64) -> Self {
        let wall = start.elapsed().as_nanos();
        let cpu = cpu_ns() - cpu;
        let index = (latencies.len() * 95).div_ceil(100) - 1;
        let p95 = *latencies.select_nth_unstable(index).1;
        Self {
            wall,
            cpu,
            p95,
            first: None,
            checksum,
        }
    }

    fn report(&self, case: &str, driver: &str, round: usize, items: usize) {
        if round > 0 {
            println!(
                "{case},{driver},{round},{items},{},{},{},{},{}",
                self.wall,
                self.cpu,
                self.p95,
                self.first.unwrap_or_default(),
                self.checksum
            );
        }
    }
}

impl Rowframe {
    async fn group(
        &mut self,
        method: Method,
        pipeline: &mut PostgresPipeline,
        prepared: &mut Prepared<'_>,
        keys: &[i64; WIDTH],
    ) -> Result<Group> {
        let mut group = [(0, 0); WIDTH];
        match method {
            Method::Serial => {
                for (&id, slot) in keys.iter().zip(&mut group) {
                    let result = Sample::lookup(&mut self.db, id).await?.unwrap();
                    let row = result.project()?;
                    *slot = (row.id, row.checksum());
                }
            }
            Method::Pipeline | Method::Prepared => {
                let results = if method == Method::Pipeline {
                    for id in keys {
                        pipeline.query(LOOKUP, &[id])?;
                    }
                    self.db.pipeline(pipeline).await?
                } else {
                    prepared
                        .pipeline(pipeline, keys.iter().map(|id| [id]))
                        .await?
                };
                assert_eq!(results.len(), WIDTH);
                for (result, slot) in results.zip(&mut group) {
                    let typed = result?.into_typed::<Sample<'static>>();
                    let mut rows = typed.rows();
                    let row = rows.next().unwrap()?;
                    *slot = (row.id, row.checksum());
                    assert!(rows.next().is_none());
                }
            }
            Method::Array => {
                let response = Sample::by_ids(&mut self.db, keys).await?;
                let mut rows = response.rows();
                for slot in &mut group {
                    let row = rows.next().unwrap()?;
                    *slot = (row.id, row.checksum());
                }
                assert!(rows.next().is_none());
            }
        }
        Ok(group)
    }

    async fn groups(
        &mut self,
        method: Method,
        pipeline: &mut PostgresPipeline,
        prepared: &mut Prepared<'_>,
        round: usize,
    ) -> Result<(Measurement, [Group; LOOKUPS / WIDTH])> {
        let mut output = [[(0, 0); WIDTH]; LOOKUPS / WIDTH];
        let mut latencies = [0; LOOKUPS / WIDTH];
        #[cfg(feature = "allocations")]
        crate::allocations::reset();
        let cpu = cpu_ns();
        let start = Instant::now();
        for (i, group) in output.iter_mut().enumerate() {
            let ids = std::array::from_fn(|j| key(i * WIDTH + j, round));
            let t = Instant::now();
            *group = self.group(method, pipeline, prepared, &ids).await?;
            latencies[i] = t.elapsed().as_nanos();
        }
        let mut measurement = Measurement::finish(start, cpu, &mut latencies, 0);
        #[cfg(feature = "allocations")]
        if round > 0 {
            let stats = crate::allocations::read();
            assert_eq!(
                (stats.calls, stats.bytes, stats.peak),
                (0, 0, 0),
                "warm {} group allocated",
                method.name()
            );
        }
        for (i, group) in output.iter_mut().enumerate() {
            if method != Method::Array {
                for (j, (id, _)) in group.iter().enumerate() {
                    assert_eq!(*id, key(i * WIDTH + j, round));
                }
            }
            group.sort_unstable();
            measurement.checksum += group.iter().map(|(_, v)| v).sum::<i64>();
        }
        Ok((measurement, output))
    }
}

async fn compare_groups(clients: &mut [Rowframe], rounds: usize) -> Result<()> {
    let (client, others) = clients.split_first_mut().unwrap();
    let mut prepared = others[0].db.prepare(LOOKUP).await?;
    let mut pipeline = PostgresPipeline::new();
    for round in 0..=rounds {
        let mut reference = None;
        for i in 0..Method::ALL.len() {
            let method = Method::ALL[(round + i) % Method::ALL.len()];
            let (sample, output) = client
                .groups(method, &mut pipeline, &mut prepared, round)
                .await?;
            if let Some(expected) = &reference {
                assert_eq!(expected, &output);
            } else {
                reference = Some(output);
            }
            sample.report("Groups", method.name(), round, LOOKUPS);
        }
    }
    Ok(())
}

// Time a complete pass and timestamp the first projected row. Always drain
// streams and portals so the next trial starts at a protocol boundary.
#[derive(Default)]
struct Scan {
    first: Option<u128>,
    checksum: i64,
    rows: usize,
}

impl Scan {
    fn add(&mut self, start: Instant, checksum: i64) {
        self.first.get_or_insert_with(|| start.elapsed().as_nanos());
        self.checksum += checksum;
        self.rows += 1;
    }
}

async fn scan(
    rf: &mut Rowframe,
    sx: &mut Sqlx,
    tp: &mut Tokio,
    driver: usize,
    id: i64,
    start: Instant,
) -> Result<Scan> {
    let mut result = Scan::default();
    match driver {
        0 => {
            let response = Sample::scan(&mut rf.db, id).await?;
            for row in response.rows() {
                result.add(start, row?.checksum());
            }
        }
        1 => {
            let mut rows = sqlx::query(SCAN).bind(id).fetch(&mut sx.db);
            while let Some(row) = rows.try_next().await? {
                result.add(start, sqlx_row(&row)?);
            }
        }
        2 => {
            let mut rows = pin!(tp.db.query_raw(&tp.scan, [&id]).await?);
            while let Some(row) = rows.try_next().await? {
                result.add(start, tokio_row(&row)?);
            }
        }
        _ => {
            let mut pages = Sample::pages(&mut rf.db, id, NonZeroU32::new(64).unwrap()).await?;
            while let Some(page) = pages.next_batch().await? {
                for row in page.rows() {
                    result.add(start, row?.checksum());
                }
            }
        }
    }
    assert_eq!(result.rows, 1024);
    Ok(result)
}

async fn scans(
    rf: &mut Rowframe,
    sx: &mut Sqlx,
    tp: &mut Tokio,
    driver: usize,
    round: usize,
) -> Result<Measurement> {
    let mut latencies = [0; SCANS];
    let mut checksum = 0;
    let mut first = 0;
    let cpu = cpu_ns();
    let start = Instant::now();
    for (i, latency) in latencies.iter_mut().enumerate() {
        let t = Instant::now();
        let result = scan(rf, sx, tp, driver, key(i, round), t).await?;
        *latency = t.elapsed().as_nanos();
        checksum += result.checksum;
        first += result.first.unwrap();
    }
    let mut measurement = Measurement::finish(start, cpu, &mut latencies, checksum);
    measurement.first = Some(first / SCANS as u128);
    Ok(measurement)
}

async fn concurrent<D: Driver>(drivers: &mut [D], round: usize) -> Result<Measurement> {
    let mut latencies = [0; LOOKUPS];
    let chunks = latencies.chunks_exact_mut(LOOKUPS / LANES);
    let lanes =
        drivers
            .iter_mut()
            .zip(chunks)
            .enumerate()
            .map(|(lane, (client, times))| async move {
                let mut checksum = 0;
                for (i, latency) in times.iter_mut().enumerate() {
                    let start = Instant::now();
                    checksum += client
                        .run(Case::Lookup, key(i * LANES + lane, round))
                        .await?;
                    *latency = start.elapsed().as_nanos();
                }
                Ok::<_, Box<dyn std::error::Error>>(checksum)
            });
    let cpu = cpu_ns();
    let start = Instant::now();
    let sums = try_join_all(lanes).await?;
    Ok(Measurement::finish(
        start,
        cpu,
        &mut latencies,
        sums.into_iter().sum(),
    ))
}

pub async fn run(endpoint: &Endpoint, rounds: usize) -> Result<()> {
    let mut rf = Vec::with_capacity(LANES);
    let mut sx = Vec::with_capacity(LANES);
    let mut tp = Vec::with_capacity(LANES);
    for _ in 0..LANES {
        rf.push(Rowframe::connect(endpoint).await?);
        sx.push(Sqlx::connect(endpoint).await?);
        tp.push(Tokio::connect(endpoint).await?);
    }
    println!("case,driver,round,items,wall_ns,cpu_ns,p95_ns,first_ns,checksum");
    compare_groups(&mut rf, rounds).await?;
    if cfg!(feature = "allocations") {
        return Ok(());
    }
    for round in 0..=rounds {
        let mut sums = [0; 3];
        for driver in ORDERS[round % ORDERS.len()] {
            let result = match driver {
                0 => concurrent(&mut rf, round).await?,
                1 => concurrent(&mut sx, round).await?,
                _ => concurrent(&mut tp, round).await?,
            };
            result.report(
                "Concurrent",
                [Rowframe::NAME, Sqlx::NAME, Tokio::NAME][driver],
                round,
                LOOKUPS,
            );
            sums[driver] = result.checksum;
        }
        assert!(sums.iter().all(|s| *s == sums[0]));
    }
    for round in 0..=rounds {
        let mut sums = [0; 4];
        for i in 0..4 {
            let driver = (round + i) % 4;
            let result = scans(&mut rf[0], &mut sx[0], &mut tp[0], driver, round).await?;
            result.report(
                "FirstRow",
                ["rowframe", "sqlx", "tokio-postgres", "portal-64"][driver],
                round,
                SCANS,
            );
            sums[driver] = result.checksum;
        }
        assert!(sums.iter().all(|s| *s == sums[0]));
    }
    Ok(())
}
