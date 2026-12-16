#[cfg(feature = "allocations")]
mod allocations;
mod clients;

use clients::{Endpoint, Rowframe, Sqlx, Tokio};
use std::{env, hint::black_box, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Copy)]
enum Case {
    Scalar,
    Lookup,
    Scan,
    Consume,
    Decode,
    Update,
}

const MAX_OPERATIONS: usize = 240;

impl Case {
    fn iterations(self) -> usize {
        if cfg!(feature = "allocations") {
            return 20;
        }
        match self {
            Self::Scalar | Self::Lookup | Self::Update => MAX_OPERATIONS,
            Self::Scan | Self::Consume => 36,
            Self::Decode => 200,
        }
    }
}

trait Driver {
    const NAME: &'static str;
    async fn run(&mut self, case: Case, key: i64) -> Result<i64>;
}

#[cfg(unix)]
fn cpu_ns() -> u64 {
    // SAFETY: clock_gettime writes a timespec to the supplied valid pointer.
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) },
        0
    );
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(not(unix))]
fn cpu_ns() -> u64 {
    0
}

async fn sample<D: Driver>(db: &mut D, case: Case, round: usize) -> Result<u64> {
    let n = if round == 0 { 24 } else { case.iterations() };
    let mut checksum = 0_u64;
    let mut latencies = [0; MAX_OPERATIONS];
    let latencies = &mut latencies[..n];
    let cpu = cpu_ns();
    let start = Instant::now();
    let mut previous = start;
    #[cfg(feature = "allocations")]
    allocations::reset();
    for (i, elapsed) in latencies.iter_mut().enumerate() {
        let key = 1 + ((i * 127 + round * 997) % 7168) as i64;
        let result = black_box(db.run(case, key).await?);
        checksum = checksum.rotate_left(9) ^ result as u64;
        let now = Instant::now();
        *elapsed = now.duration_since(previous).as_nanos();
        previous = now;
    }
    #[cfg(feature = "allocations")]
    let allocations::Stats {
        calls, bytes, peak, ..
    } = allocations::read();
    #[cfg(not(feature = "allocations"))]
    let (calls, bytes, peak) = ("", "", "");
    let wall = previous.duration_since(start).as_nanos();
    let used = cpu_ns() - cpu;
    if round != 0 {
        let p95 = latencies.select_nth_unstable((n * 95).div_ceil(100) - 1).1;
        println!(
            "{case:?},{round},{},{n},{wall},{used},{calls},{bytes},{checksum},{p95},{peak}",
            D::NAME
        );
    }
    Ok(checksum)
}

const ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
    [1, 0, 2],
    [0, 2, 1],
];

async fn compare() -> Result<()> {
    let port = env::var("ROWFRAME_BENCH_PORT")?.parse()?;
    let password = env::var("ROWFRAME_BENCH_PASSWORD")?;
    let rounds = env::var("ROWFRAME_BENCH_ROUNDS")
        .unwrap_or_else(|_| "12".into())
        .parse::<usize>()?;
    assert!(rounds > 0);
    let endpoint = Endpoint {
        port,
        password,
        socket_dir: env::var_os("ROWFRAME_BENCH_SOCKET_DIR").map(Into::into),
    };
    if env::args().nth(1).as_deref() == Some("experiments") {
        return clients::experiments::run(&endpoint, rounds).await;
    }
    let mut rf = Rowframe::connect(&endpoint).await?;
    let mut sx = Sqlx::connect(&endpoint).await?;
    let mut tp = Tokio::connect(&endpoint).await?;
    println!(
        "case,round,driver,operations,wall_ns,cpu_ns,allocations,bytes,checksum,p95_ns,peak_bytes"
    );
    for case in [
        Case::Scalar,
        Case::Lookup,
        Case::Scan,
        Case::Consume,
        Case::Decode,
        Case::Update,
    ] {
        for round in 0..=rounds {
            let mut sums = [0; 3];
            for driver in ORDERS[round % ORDERS.len()] {
                sums[driver] = match driver {
                    0 => sample(&mut rf, case, round).await?,
                    1 => sample(&mut sx, case, round).await?,
                    _ => sample(&mut tp, case, round).await?,
                };
            }
            assert!(
                sums[0] == sums[1] && sums[1] == sums[2],
                "{case:?} round {round}: {sums:?}"
            );
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(compare())
}
