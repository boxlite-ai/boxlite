use crate::{Error, Valkey, error::timed_out};
use cp_contracts::redis::slot;
use redis::{Arg, Cmd, Value};
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, RwLock},
};

// Bound retained source text even if a caller generates scripts dynamically.
// Only the server knows which scripts are resident on the current primary.
fn digest(script: &str) -> Arc<str> {
    type Digests = HashMap<Box<str>, Arc<str>>;
    static CACHE: LazyLock<RwLock<Digests>> = LazyLock::new(Default::default);
    if let Some(hit) = CACHE.read().unwrap().get(script) {
        return hit.clone();
    }
    let hash: Arc<str> = format!("{:x}", Sha1::digest(script.as_bytes())).into();
    if script.len() <= 64 * 1024 {
        let mut entries = CACHE.write().unwrap();
        if entries.len() < 128 {
            entries.insert(script.into(), hash.clone());
        }
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Write,
}

impl Valkey {
    /// Results preserve command order, including each Value::ServerError.
    /// There is no cross-command atomicity. Never resend a partial write as a whole.
    pub async fn pipeline(&self, commands: Vec<Cmd>, effect: Effect) -> Result<Vec<Value>, Error> {
        if commands.is_empty() || commands.len() > self.config.max_commands {
            return Err(Error::InvalidCommand);
        }
        let mut pipe = redis::Pipeline::with_capacity(commands.len());
        for command in commands {
            validate_command(&command, effect)?;
            pipe.add_command(command);
        }
        self.send(pipe, effect).await
    }

    /// Run trusted scripts. Reserve the native NOSCRIPT reply for the server.
    pub async fn eval(&self, script: &str, keys: &[&str], args: &[&str]) -> Result<Value, Error> {
        validate_keys(keys)?;
        let command = |name: &str, body: &str| {
            let mut pipe = redis::pipe();
            pipe.cmd(name).arg(body).arg(keys.len()).arg(keys).arg(args);
            pipe
        };
        let hash = digest(script);
        let reply = self.script_reply(command("EVALSHA", &hash)).await?;
        // An explicit cache miss is the only proof that execution never began.
        // EVAL routes by the same key, unlike a separate SCRIPT LOAD.
        let reply = match reply {
            Value::ServerError(ref e)
                if e.code() == "NOSCRIPT"
                    && matches!(
                        e.details(),
                        Some("No matching script." | "No matching script. Please use EVAL.")
                    ) =>
            {
                self.script_reply(command("EVAL", script)).await?
            }
            other => other,
        };
        reply.extract_error().map_err(Error::UnknownWrite)
    }

    async fn script_reply(&self, pipe: redis::Pipeline) -> Result<Value, Error> {
        let mut values = self.send(pipe, Effect::Write).await?;
        if values.len() != 1 {
            return Err(Error::UnknownWrite(timed_out()));
        }
        Ok(values.swap_remove(0))
    }
}

fn validate_keys(keys: &[&str]) -> Result<(), Error> {
    let Some(first) = keys.first() else {
        return Err(Error::InvalidCommand);
    };
    let expected = slot(first);
    if keys.iter().any(|key| slot(key) != expected) {
        return Err(Error::CrossSlot);
    }
    Ok(())
}

fn validate_command(command: &Cmd, effect: Effect) -> Result<(), Error> {
    let Some(Arg::Simple(name)) = command.args_iter().next() else {
        return Err(Error::InvalidCommand);
    };
    // Bound normalization by the longest command on the allowlist.
    let mut buffer = [0; "ZRANGEBYSCORE".len()];
    let upper = buffer.get_mut(..name.len()).ok_or(Error::InvalidCommand)?;
    upper.copy_from_slice(name);
    upper.make_ascii_uppercase();
    match std::str::from_utf8(upper).map_err(|_| Error::InvalidCommand)? {
        "PING" | "GET" | "HGET" | "HMGET" | "HGETALL" | "HLEN" | "HEXISTS" | "SMEMBERS"
        | "SCARD" | "SISMEMBER" | "ZRANGE" | "ZRANGEBYSCORE" | "ZSCORE" | "ZCARD" | "PTTL"
        | "TTL" | "EXISTS" | "TYPE" => Ok(()),
        "SET" | "HSET" | "HDEL" | "HINCRBY" | "DEL" | "SADD" | "SREM" | "ZADD" | "ZREM"
        | "PEXPIRE" | "EXPIRE" | "INCR" | "INCRBY"
            if effect == Effect::Write =>
        {
            Ok(())
        }
        _ => Err(Error::InvalidCommand),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_retry_semantics_are_checked_before_io() {
        validate_keys(&["bl:v1:dev:runner:{r1}:reg", "bl:v1:dev:runner:{r1}:ledger"]).unwrap();
        assert!(matches!(
            validate_keys(&["{r1}:hold", "{o:01}:op"]),
            Err(Error::CrossSlot)
        ));
        assert!(matches!(validate_keys(&[]), Err(Error::InvalidCommand)));
        assert!(validate_command(&redis::cmd("set"), Effect::Read).is_err());
        assert!(validate_command(&redis::cmd("EVAL"), Effect::Write).is_err());
        assert!(validate_command(&redis::cmd("hmget"), Effect::Read).is_ok());
    }

    #[test]
    fn command_names_are_case_insensitive_and_never_truncated() {
        assert!(validate_command(&redis::cmd("zRangeByScore"), Effect::Read).is_ok());
        assert!(validate_command(&redis::cmd("ZRANGEBYSCOREX"), Effect::Read).is_err());
        assert!(validate_command(&redis::cmd("hSeT"), Effect::Write).is_ok());
        assert!(validate_command(&redis::cmd("hSeT"), Effect::Read).is_err());
        assert!(validate_command(redis::Cmd::new().arg(&[0xff_u8][..]), Effect::Write).is_err());
    }
}
