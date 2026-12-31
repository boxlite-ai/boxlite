//! Organization admission owns a separate receipt from the host reservation.
mod allocation;
mod recovery;
pub(crate) use allocation::Refresh;

use super::{
    Cache,
    operation::{Operation, Phase, bucket, checks},
};
use crate::worker::commerce::Balances;
use crate::{
    Access, Action, ApiError, ResultOf, UNKNOWN,
    commerce::{Commerce, Entitlement},
    middleware::ScheduleStep,
};
use cp_contracts::redis::Key;
use cp_database::Database;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Denial {
    Exhausted,
    Balance,
    Unavailable,
}

impl Denial {
    pub fn error(self) -> ApiError {
        match self {
            Self::Exhausted => ApiError::new(429, "resource_exhausted"),
            Self::Balance => ApiError::new(403, "insufficient_balance"),
            Self::Unavailable => ApiError::new(503, "commerce_unavailable"),
        }
    }

    pub fn from_error(error: ApiError) -> Option<Self> {
        [Self::Exhausted, Self::Balance, Self::Unavailable]
            .into_iter()
            .find(|reason| reason.error().code == error.code)
    }
}

pub(super) enum Settlement {
    None,
    Check,
    Reserve,
    Keep,
    Commit,
    Return,
}

impl Settlement {
    pub fn for_transition(op: &Operation, next: &mut Operation) -> Self {
        if op.action != Action::Create {
            return Self::None;
        }
        let held = op.quota_hold_id.is_some();
        match next.phase {
            Phase::Binding if held => Self::Keep,
            Phase::Binding => {
                next.quota_hold_id = Some(op.id.clone());
                Self::Reserve
            }
            Phase::Waiting if !held => Self::Check,
            Phase::Waiting | Phase::Done | Phase::Confirming | Phase::AwaitingCapacity(_)
                if held =>
            {
                next.quota_hold_id = None;
                // An early Stop/Delete may supersede delivery of a successful
                // Create. Its formal owner still counts until deletion.
                if matches!(next.phase, Phase::Confirming | Phase::AwaitingCapacity(_))
                    && next.recovery.is_none()
                    && matches!(next.status, 201 | 409)
                {
                    Self::Commit
                } else {
                    Self::Return
                }
            }
            _ => Self::None,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::None => "",
            Self::Check => "check",
            Self::Reserve => "hold",
            Self::Keep => "keep",
            Self::Commit => "commit",
            Self::Return => "return",
        }
    }
}

pub(crate) struct Quota {
    cache: Cache,
    db: Database,
    commerce: Commerce,
    access: Arc<dyn Access>,
    negative: Balances,
    rounds: allocation::Rounds,
}

impl Quota {
    #[cfg(test)]
    pub(crate) fn test_clients(
        &self,
    ) -> (&Database, &Arc<cp_valkey::Valkey>, &cp_commerce::Commerce) {
        (&self.db, &self.cache.db, &self.commerce.client)
    }

    pub fn new(
        cache: Cache,
        db: Database,
        commerce: Commerce,
        access: Arc<dyn Access>,
        negative: Balances,
    ) -> Self {
        Self {
            cache,
            db,
            commerce,
            access,
            negative,
            rounds: Default::default(),
        }
    }

    pub async fn check_balance(&self, org: &str) -> Result<(), Denial> {
        // Only a freshly restarted API needs to wait for its first view.
        let check = |blocked| {
            if blocked {
                Err(Denial::Balance)
            } else {
                Ok(())
            }
        };
        if let Some(ids) = self.negative.borrow().as_ref() {
            return check(ids.contains(org));
        }
        let mut view = self.negative.clone();
        let ready = view
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Denial::Unavailable)?;
        check(ready.as_ref().is_some_and(|ids| ids.contains(org)))
    }

    pub async fn authorize(
        &self,
        op: &Operation,
        stale: Option<u64>,
    ) -> Result<Entitlement, Denial> {
        let admin = ScheduleStep::Quota
            .child("api.box_limits")
            .finish(self.access.box_limits(&op.org).await)
            .map_err(|_| Denial::Unavailable)?;
        let entitlement = ScheduleStep::Quota.child("api.entitlement");
        let value = self
            .commerce
            .current(&op.org, admin, stale)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "organization plan is unverified");
                Denial::Unavailable
            });
        let value = entitlement.finish_with(value, |e| e.error().status)?;
        ScheduleStep::Quota
            .child("api.check_balance")
            .finish_with(self.check_balance(&op.org).await, |e| e.error().status)?;
        let limits = value.per_box_limits;
        if op.amount.cpu_milli > limits.max_cpu_per_box.saturating_mul(1000)
            || op.amount.memory_mib > limits.max_memory_per_box.saturating_mul(1024)
            || op.amount.disk_bytes > limits.max_disk_per_box.saturating_mul(1 << 30)
        {
            return Err(Denial::Exhausted);
        }
        Ok(value)
    }

    pub async fn release(&self, op: &Operation) -> ResultOf<()> {
        let slice = bucket(&op.creation)?;
        let quota = self.cache.key(Key::Quota(slice, &op.org))?;
        let create = self.cache.key(Key::Operation(slice, &op.creation))?;
        let keys = [
            format!("{quota}:held"),
            format!("{quota}:used"),
            quota.clone(),
            create,
            format!("{quota}:pending"),
            self.cache.key(Key::QueueLimit(slice, &op.org))?,
            checks(&self.cache, slice)?,
        ];
        for _ in 0..3 {
            match self
                .cache
                .eval::<i64>(
                    concat!(
                        include_str!("quota/evidence.lua"),
                        "\n",
                        include_str!("quota/release.lua")
                    ),
                    &keys,
                    &[&op.box_id, &op.creation],
                )
                .await?
            {
                1 => return Ok(()),
                -1 => self.repair_slice(&op.org, slice).await?,
                _ => return Err(UNKNOWN),
            }
        }
        Err(UNKNOWN)
    }
}
