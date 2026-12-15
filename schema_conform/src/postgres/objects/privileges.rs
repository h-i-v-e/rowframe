use std::collections::BTreeSet;

use ::postgres::Transaction;

use crate::{
    Error,
    postgres::{database_error, sql::quote_identifier},
};

use super::{Routine, apply::execute};

#[derive(Eq, PartialEq)]
pub(super) struct RoutineMetadata {
    owner: String,
    comment: Option<String>,
    privileges: Vec<Privilege>,
}

#[derive(Eq, PartialEq)]
struct Privilege {
    grantee: String,
    grantor: String,
    with_grant_option: bool,
}

impl RoutineMetadata {
    pub fn read(tx: &mut Transaction<'_>, oid: u32) -> Result<Self, Error> {
        let operation = "inspect PostgreSQL routine ownership and grants";
        let (owner, comment) = tx
            .query_one(
                "SELECT pg_catalog.pg_get_userbyid(proowner)::text,
                    pg_catalog.obj_description(oid, 'pg_proc')
               FROM pg_catalog.pg_proc WHERE oid = $1",
                &[&oid],
            )
            .and_then(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .map_err(|error| database_error(operation, error))?;
        let privileges = tx.query(
            "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC'
                         ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
                    pg_catalog.pg_get_userbyid(a.grantor)::text, a.is_grantable
               FROM pg_catalog.pg_proc AS p,
                    pg_catalog.aclexplode(COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))) AS a
              WHERE p.oid = $1 ORDER BY 1, 2, 3",
            &[&oid],
        ).and_then(|rows| rows.into_iter().map(|row| Ok(Privilege {
            grantee: row.try_get(0)?,
            grantor: row.try_get(1)?,
            with_grant_option: row.try_get(2)?,
        })).collect()).map_err(|error| database_error(operation, error))?;
        Ok(Self {
            owner,
            comment,
            privileges,
        })
    }

    pub fn restore(
        &self,
        tx: &mut Transaction<'_>,
        routine: &Routine,
        oid: u32,
    ) -> Result<usize, Error> {
        let object = format!("{} {}", routine.keyword, routine.identity());
        let mut current = Self::read(tx, oid)?;
        let mut count = 0;
        if current.owner != self.owner {
            execute(
                tx,
                &format!("ALTER {object} OWNER TO {}", quote_identifier(&self.owner)),
            )?;
            count += 1;
            current = Self::read(tx, oid)?;
        }
        if current.privileges != self.privileges {
            count += self.restore_privileges(tx, &object, &current.privileges)?;
        }
        if let Some(comment) = &self.comment {
            let escaped = comment.replace('\'', "''");
            execute(tx, &format!("COMMENT ON {object} IS '{escaped}'"))?;
            count += 1;
        }
        if Self::read(tx, oid)? != *self {
            return Err(Error::Unsupported(format!(
                "could not preserve PostgreSQL routine ownership, comments, or grants for {object}"
            )));
        }
        Ok(count)
    }

    fn restore_privileges(
        &self,
        tx: &mut Transaction<'_>,
        object: &str,
        current: &[Privilege],
    ) -> Result<usize, Error> {
        let mut count = 0;
        if !current.is_empty() {
            let grantees = current
                .iter()
                .map(|grant| grant.grantee.as_str())
                .collect::<BTreeSet<_>>();
            let grantees = grantees.into_iter().collect::<Vec<_>>().join(", ");
            execute(tx, &format!("REVOKE EXECUTE ON {object} FROM {grantees}"))?;
            count += 1;
        }
        for grant in &self.privileges {
            let option = if grant.with_grant_option {
                " WITH GRANT OPTION"
            } else {
                ""
            };
            execute(
                tx,
                &format!("GRANT EXECUTE ON {object} TO {}{option}", grant.grantee),
            )?;
            count += 1;
        }
        Ok(count)
    }
}
