use super::encode::{self, Part};
use super::receive::{ExchangeOutput, Phase, PostgresTransactionStatus};
use super::{EncodedParameter, ParamType, PostgresFormats, types};
use crate::{Error, validate_sql};

const CAPACITY: usize = 32;

// The slot names are reused for the lifetime of the connection so an error
// cannot leave an unbounded collection of prepared statements on the server.
static NAMES: [[u8; 18]; CAPACITY] = {
    let mut names = [*b"rowframe_cache_00\0"; CAPACITY];
    let mut slot = 0;
    while slot < CAPACITY {
        names[slot][15] += (slot / 10) as u8;
        names[slot][16] += (slot % 10) as u8;
        slot += 1;
    }
    names
};

#[derive(Default)]
pub(super) struct StatementCache {
    slots: Vec<Option<StatementKey>>,
    next_slot: usize,
}

struct StatementKey {
    sql: &'static str,
    types: Vec<ParamType>,
}

pub(super) struct PendingStatement {
    slot: usize,
    key: StatementKey,
}

pub(super) struct CachedRequest<I> {
    pub(super) pending: Option<PendingStatement>,
    pub(super) phase: Phase,
    pub(super) message: I,
}

impl StatementCache {
    pub(super) fn request<'a>(
        &mut self,
        sql: &'static str,
        params: &'a [EncodedParameter<'a>],
        buffer: &'a [u8],
        formats: PostgresFormats<'a>,
        status: PostgresTransactionStatus,
    ) -> Result<CachedRequest<impl Iterator<Item = Part<'a>> + use<'a>>, Error> {
        // Only explicit OIDs can enter the cache, so an idle hit already
        // proves that no parameter needs inference. Transaction-local types
        // may disappear on rollback and must not reuse cached statements.
        let can_reuse = match status {
            PostgresTransactionStatus::Idle => true,
            PostgresTransactionStatus::InTransaction => params
                .iter()
                .all(|param| types::name(types::oid(param.ty)).is_some()),
            PostgresTransactionStatus::FailedTransaction => false,
        };
        if can_reuse
            && let Some(slot) = self.slots.iter().position(|entry| {
                entry.as_ref().is_some_and(|key| {
                    (std::ptr::eq(key.sql, sql) || key.sql == sql)
                        && key
                            .types
                            .iter()
                            .copied()
                            .eq(params.iter().map(|param| param.ty))
                })
            })
        {
            let message = encode::cached_query(&NAMES[slot], None, false, params, buffer, formats)?;
            return Ok(CachedRequest {
                pending: None,
                phase: Phase::Bind,
                message,
            });
        }

        validate_sql(sql)?;
        // A plan parsed in a transaction may capture temporary changes to
        // settings or result types that end at COMMIT as well as ROLLBACK.
        if status != PostgresTransactionStatus::Idle
            || params.iter().any(|param| param.ty == ParamType::Infer)
        {
            let message = encode::cached_query(b"\0", Some(sql), false, params, buffer, formats)?;
            return Ok(CachedRequest {
                pending: None,
                phase: Phase::ParseQuery,
                message,
            });
        }

        let new_slot = if self.slots.len() < CAPACITY {
            self.slots.len()
        } else {
            self.next_slot
        };
        let slot = self
            .slots
            .iter()
            .position(Option::is_none)
            .unwrap_or(new_slot);
        let close = slot < self.slots.len();
        let message =
            encode::cached_query(&NAMES[slot], Some(sql), close, params, buffer, formats)?;
        let mut types = Vec::new();
        types.try_reserve_exact(params.len())?;
        types.extend(params.iter().map(|param| param.ty));
        if !close {
            self.slots.try_reserve_exact(CAPACITY - self.slots.len())?;
            self.slots.push(None);
        }
        let phase = if close {
            Phase::CloseQuery
        } else {
            Phase::ParseQuery
        };
        let key = StatementKey { sql, types };
        Ok(CachedRequest {
            pending: Some(PendingStatement { slot, key }),
            phase,
            message,
        })
    }

    pub(super) fn complete(
        &mut self,
        pending: Option<PendingStatement>,
        output: &ExchangeOutput,
        status: PostgresTransactionStatus,
    ) {
        if let Some(PendingStatement { slot, key }) = pending
            && !output.invalidates_prepared()
        {
            self.slots[slot] = (status == PostgresTransactionStatus::Idle).then_some(key);
            self.next_slot = (slot + 1) % CAPACITY;
        }
    }

    pub(super) fn invalidate(&mut self) {
        // Keep track of the slot names that could still exist on the server.
        self.slots.fill_with(|| None);
        self.next_slot = 0;
    }

    pub(super) fn reset(&mut self) {
        self.slots.clear();
        self.next_slot = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        PostgresFormat,
        receive::{Exchange, Frame, ResultMode},
    };
    use super::*;

    #[test]
    fn hits_require_explicit_matching_oids_and_a_reusable_transaction_state() {
        use PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};
        const SQL: &str = "SELECT $1";
        let custom = types::from_oid(50_000);
        let mut cache = StatementCache {
            slots: [ParamType::Integer, custom]
                .map(|ty| {
                    Some(StatementKey {
                        sql: SQL,
                        types: vec![ty],
                    })
                })
                .into(),
            next_slot: 0,
        };
        for (ty, status, hit) in [
            (ParamType::Integer, Idle, true),
            (ParamType::Integer, InTransaction, true),
            (ParamType::Integer, FailedTransaction, false),
            (custom, Idle, true),
            (custom, InTransaction, false),
            (ParamType::Infer, Idle, false),
            (ParamType::Infer, InTransaction, false),
        ] {
            let params = [EncodedParameter::null(ty)];
            let request = cache
                .request(SQL, &params, &[], PostgresFormat::Binary.into(), status)
                .unwrap();
            assert_eq!(
                matches!(request.phase, Phase::Bind),
                hit,
                "{ty:?} {status:?}"
            );
            assert!(request.pending.is_none());
        }
    }

    #[test]
    fn replacing_a_cached_statement_with_begin_invalidates_the_displaced_key() {
        let mut cache = StatementCache {
            slots: (0..CAPACITY)
                .map(|_| {
                    Some(StatementKey {
                        sql: "SELECT 1",
                        types: Vec::new(),
                    })
                })
                .collect(),
            next_slot: 0,
        };
        let request = cache
            .request(
                "BEGIN",
                &[],
                &[],
                PostgresFormat::Binary.into(),
                PostgresTransactionStatus::Idle,
            )
            .unwrap();
        assert!(matches!(request.phase, Phase::CloseQuery));

        let mut exchange = Exchange::new(Phase::Execute, ResultMode::Command);
        exchange
            .accept(Frame {
                start: 0,
                tag: b'C',
                body: b"BEGIN\0",
            })
            .unwrap();
        let ready = exchange
            .accept(Frame {
                start: 11,
                tag: b'Z',
                body: b"T",
            })
            .unwrap()
            .unwrap();
        cache.complete(request.pending, &ready.result.unwrap(), ready.status);

        assert!(cache.slots[0].is_none());
        assert!(cache.slots[1].is_some());
    }
}
