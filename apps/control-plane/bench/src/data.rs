use crate::{Result, Sample};
use cp_database::Database;
use cp_valkey::{Effect, Valkey};
use std::{env, time::Instant};
use uuid::Uuid;

fn local(name: &str, scheme: &str) -> Result<String> {
    let value = env::var(name)?;
    let url = url::Url::parse(&value)?;
    if url.scheme() != scheme
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || url.query().is_some()
    {
        return Err("expected isolated loopback endpoint".into());
    }
    Ok(value)
}

pub struct Pg {
    db: Database,
    org: String,
    batch: usize,
}

impl Pg {
    pub async fn start(batch: usize) -> Result<Self> {
        let config = cp_database::Config {
            min_connections: 4,
            max_connections: 4,
            ..Default::default()
        };
        let db = Database::connect(&local("CP_DATABASE_URL", "postgres")?, &config).await?;
        Ok(Self {
            db,
            org: Uuid::new_v4().to_string(),
            batch,
        })
    }

    pub async fn send(&self, id: u64, sample: &mut Sample) -> Result<()> {
        let start = Instant::now();
        let mut tx = self.db.begin().await?;
        sample.wait += start.elapsed();
        let ids: Vec<_> = (0..self.batch)
            .map(|row| {
                format!(
                    "{}{:08x}",
                    &self.org[..4],
                    id * self.batch as u64 + row as u64
                )
            })
            .collect();
        let result=sqlx::query("INSERT INTO box_lifecycle
        (box_id,org_id,operation_id,request_hash,attempt_no,creation_result_id,creation_result_hash,
         creation_response,region_id,runner_id,owner_version,box_version,run_epoch,state,created_at,updated_at)
        SELECT id,$1::text::uuid,id,'request',1,id,'hash',$2,'local',$1::text::uuid,1,1,1,'STARTED',now(),now()
        FROM unnest($3::text[]) id").bind(&self.org).bind(vec![1u8;128]).bind(&ids).execute(&mut *tx).await?;
        if result.rows_affected() != self.batch as u64 {
            return Err("batch size mismatch".into());
        }
        self.db.commit(tx).await?;
        Ok(())
    }

    pub async fn close(self) -> Result<()> {
        sqlx::query("DELETE FROM box_lifecycle WHERE org_id=$1::text::uuid")
            .bind(&self.org)
            .execute(self.db.pool())
            .await?;
        self.db.close().await?;
        Ok(())
    }
}

pub struct Cache {
    cache: Valkey,
    key: String,
    lua: bool,
}

impl Cache {
    pub async fn start(lua: bool) -> Result<Self> {
        let cache = Valkey::connect(&local("CP_VALKEY_URL", "redis")?, &Default::default()).await?;
        let key = format!("bl:v1:dev:runner:{{{}}}:bench", Uuid::new_v4());
        let result = cache
            .pipeline(
                vec![
                    redis::cmd("SET")
                        .arg(&key)
                        .arg("0")
                        .arg("EX")
                        .arg(3600)
                        .clone(),
                ],
                Effect::Write,
            )
            .await?;
        if result != [redis::Value::Okay] {
            return Err("initialization failed".into());
        }
        Ok(Self { cache, key, lua })
    }

    pub async fn send(&self) -> Result<()> {
        let values = if self.lua {
            let script = "local a={} for i=1,8 do a[i]=redis.call('INCR',KEYS[1]) end return a";
            let redis::Value::Array(items) = self.cache.eval(script, &[&self.key], &[]).await?
            else {
                return Err("unexpected Lua reply".into());
            };
            items
        } else {
            let commands = (0..8)
                .map(|_| redis::cmd("INCR").arg(&self.key).clone())
                .collect();
            self.cache.pipeline(commands, Effect::Write).await?
        };
        if values.len() != 8 || !values.iter().all(|v| matches!(v, redis::Value::Int(_))) {
            return Err("cache operation failed".into());
        }
        Ok(())
    }

    pub async fn close(self) -> Result<()> {
        let rows = self
            .cache
            .pipeline(
                vec![redis::cmd("DEL").arg(&self.key).clone()],
                Effect::Write,
            )
            .await?;
        self.cache.close().await?;
        if rows != [redis::Value::Int(1)] {
            return Err("benchmark key missing".into());
        }
        Ok(())
    }
}
