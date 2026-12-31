use crate::{Error, Valkey, error::timed_out};
use cp_common::telemetry::client::{CallResult, DatabaseCall};
use cp_contracts::redis::slot;
use redis::{Arg, Cmd, Value};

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
        let count = commands.len();
        let mut pipe = redis::Pipeline::with_capacity(count);
        for command in commands {
            validate_command(&command, effect)?;
            pipe.add_command(command);
        }
        let call = self.metrics.database(DatabaseCall::Pipeline(count));
        let reply = self.send(pipe, effect).await;
        call.finish(match &reply {
            Ok(values) if values.iter().any(|v| matches!(v, Value::ServerError(_))) => {
                CallResult::Error
            }
            Ok(_) => CallResult::Ok,
            Err(e) => failure(e),
        });
        reply
    }

    /// Use EVAL directly. The proxy can send EVALSHA and SCRIPT LOAD to different nodes.
    pub async fn eval(&self, script: &str, keys: &[&str], args: &[&str]) -> Result<Value, Error> {
        validate_keys(keys)?;
        let mut pipe = redis::pipe();
        pipe.cmd("EVAL")
            .arg(script)
            .arg(keys.len())
            .arg(keys)
            .arg(args);
        let call = self.metrics.database(DatabaseCall::Eval);
        let result = self.send(pipe, Effect::Write).await.and_then(|mut values| {
            // A Lua runtime error can occur after a partial mutation.
            values
                .pop()
                .ok_or_else(|| Error::UnknownWrite(timed_out()))?
                .extract_error()
                .map_err(Error::UnknownWrite)
        });
        call.finish(match &result {
            Ok(_) => CallResult::Ok,
            Err(e) => failure(e),
        });
        result
    }
}

fn failure(error: &Error) -> CallResult {
    match error {
        Error::Busy => CallResult::Timeout,
        Error::RetryRead(e) if e.is_timeout() => CallResult::Timeout,
        Error::UnknownWrite(_) => CallResult::Unknown,
        _ => CallResult::Error,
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
