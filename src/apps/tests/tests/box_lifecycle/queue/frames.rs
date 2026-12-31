//! Identify the first operation transition before letting it reach Envoy.
use super::*;

pub(super) const SCRIPT: &str = concat!(
    include_str!("../../../../api/src/backend/core.lua"),
    "\n",
    include_str!("../../../../api/src/store/quota/evidence.lua"),
    "\n",
    include_str!("../../../../api/src/store/operation.lua")
);

#[derive(Clone)]
pub(super) struct Write {
    pub data: Value,
    pub projection: CreateOperation,
    pub due: u64,
    pub deadline: u64,
}

impl Write {
    pub(super) fn from_command(
        case: &Case<'_>,
        args: &[Vec<u8>],
        waiting: Option<&Write>,
    ) -> Test<Option<Self>> {
        let relevant = args.get(14).is_some_and(|v| v == case.id.as_bytes())
            || args.get(3).is_some_and(|v| v == case.record.as_bytes());
        use sha1::{Digest, Sha1};
        let script = match args.first().map(Vec::as_slice) {
            Some(b"EVAL") => args.get(1).is_some_and(|v| v == SCRIPT.as_bytes()),
            Some(b"EVALSHA") => args
                .get(1)
                .is_some_and(|v| v == format!("{:x}", Sha1::digest(SCRIPT)).as_bytes()),
            _ => false,
        };
        if !relevant || (!script && args.len() != 28) {
            return Ok(None);
        }
        require(
            args.len() == 28 && script && args[2] == b"9",
            "operation script or arity",
        )?;
        let argv = &args[12..];
        let data: Value = serde_json::from_slice(&argv[3]).map_err(|_| "operation payload")?;
        let phase = data["phase"].as_str().ok_or("missing operation phase")?;
        if phase
            != if waiting.is_some() {
                "Binding"
            } else {
                "Waiting"
            }
        {
            return Ok(None);
        }
        let fields: Fields =
            serde_json::from_slice(&argv[11]).map_err(|_| "operation projection")?;
        let projection = CreateOperation::read(&fields)?;
        require(projection.fields()? == fields, "noncanonical projection")?;
        let due = data["queue_deadline"].as_u64().ok_or("queue deadline")?;
        let deadline = data["deadline"].as_u64().ok_or("operation deadline")?;
        let frame = Self {
            data,
            projection,
            due,
            deadline,
        };
        frame.validate(case, &args[3..12], argv, waiting)?;
        Ok(Some(frame))
    }

    pub(super) fn check_id(&self) -> String {
        let op = &self.projection;
        format!(
            "{}:{}:{}:create:{}:{}",
            op.operation_id, op.attempt_no, op.op_rev, op.org_id, op.box_id
        )
    }

    pub(super) fn attempt_key(&self) -> Test<Key<'_>> {
        let op = &self.projection;
        Ok(Key::Hold(
            op.runner_id.as_deref().ok_or("missing target Runner")?,
            op.hold_id.as_deref().ok_or("missing target hold")?,
            op.attempt_no,
        ))
    }

    fn validate(
        &self,
        case: &Case<'_>,
        keys: &[Vec<u8>],
        argv: &[Vec<u8>],
        waiting: Option<&Write>,
    ) -> Test {
        let op = &self.projection;
        let data = &self.data;
        let initial = waiting.is_none();
        let old_rev = waiting.map_or(0, |w| w.projection.op_rev);
        let attempt = u32::from(!initial);
        let pod = case.pod.to_string();
        let env = &case.rig.cfg.environment;
        let org = &case.rig.inventory.org;
        let region = &case.rig.cfg.region;
        require(
            op.box_id.len() == 12
                && op.box_id.bytes().all(|b| b.is_ascii_hexdigit())
                && operation_slice(&op.box_id) == SLICE
                && op.box_id != case.first.box_id,
            "unexpected Box identity",
        )?;
        let expected = [
            case.record.clone(),
            case.checks.clone(),
            case.creating(&op.box_id)?,
            Key::Queue(SLICE, &pod).name(env)?,
            case.limit.clone(),
            format!("{}:held", case.quota),
            format!("{}:used", case.quota),
            format!("{}:pending", case.quota),
            case.quota.clone(),
        ];
        require(
            keys.iter()
                .zip(&expected)
                .all(|(k, wanted)| k == wanted.as_bytes()),
            "wrong transition key",
        )?;
        let at: u64 = std::str::from_utf8(&argv[6])?.parse()?;
        require(
            self.deadline.checked_sub(self.due) == Some(4850)
                && at >= self.deadline.saturating_sub(6000)
                && at < self.due
                && at <= now(),
            "transition outside queue window",
        )?;
        require(
            data["id"] == case.id
                && data["org"] == *org
                && data["pod"] == pod
                && data["box_id"] == op.box_id
                && data["action"] == "Create"
                && data["keyed"] == true
                && data["hash"] == case.first.request_hash
                && data["rev"] == old_rev + 1
                && data["attempt"] == attempt
                && data["round_id"] == 1
                && data["status"] == 0
                && data["denial"].is_null()
                && data["amount"] == serde_json::to_value(case.first.requested)?
                && data["required_caps"] == json!(case.first.required_caps),
            "transition identity or revision",
        )?;
        let mut view = case.first.clone();
        view.operation_id.clone_from(&case.id);
        view.box_id.clone_from(&op.box_id);
        view.phase = if initial { "queued" } else { "bound" }.into();
        view.op_rev = old_rev + 1;
        view.attempt_no = attempt;
        view.round_id = 1;
        view.pod_uid = initial.then(|| pod.clone());
        view.enqueued_ms = initial.then_some(at);
        view.deadline_ms = initial.then_some(self.due);
        view.quota_hold_id = (!initial).then(|| case.id.clone());
        view.target_region_id = (!initial).then(|| region.clone());
        view.runner_id = (!initial).then(|| case.rig.inventory.runner.runner_id.clone());
        view.hold_id = data["target"]["hold"].as_str().map(String::from);
        require(
            &view == op && data["quota_hold_id"] == json!(view.quota_hold_id),
            "inconsistent projection",
        )?;
        if let Some(previous) = waiting {
            let mut next = previous.data.clone();
            next["phase"] = json!("Binding");
            next["rev"] = json!(view.op_rev);
            next["attempt"] = json!(attempt);
            next["quota_hold_id"] = json!(view.quota_hold_id);
            next["target"] = data["target"].clone();
            require(
                *data == next
                    && data["target"]["runner"] == json!(view.runner_id)
                    && data["target"]["process"] == case.rig.runner.process_id()
                    && view
                        .hold_id
                        .as_ref()
                        .is_some_and(|id| Uuid::parse_str(id).is_ok()),
                "changed waiter or binding",
            )?;
        } else {
            require(data["target"].is_null(), "admission with target")?;
        }

        let (due, state, mode, timing, charge) = if initial {
            (self.due, "wait", "replay", "any", "check")
        } else {
            (self.deadline, "active", "unique", "live", "hold")
        };
        let args = [
            old_rev.to_string(),
            pod,
            case.id.clone(),
            due.to_string(),
            state.into(),
            at.to_string(),
            self.deadline.to_string(),
            mode.into(),
            timing.into(),
            self.check_id(),
            charge.into(),
            op.box_id.clone(),
            "9".into(),
            case.expires.to_string(),
        ];
        require(
            argv.iter()
                .enumerate()
                .filter_map(|(i, v)| (!matches!(i, 3 | 11)).then_some(v))
                .zip(args)
                .all(|(v, expected)| v == expected.as_bytes()),
            "wrong operation argument",
        )
    }
}
