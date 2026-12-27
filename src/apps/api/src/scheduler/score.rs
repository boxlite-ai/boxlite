//! Normalize pressure and commitments separately. Disk affects ranking, not admission.
pub(super) struct Pressure {
    pub cpu: f64,
    pub memory: f64,
    pub disk: f64,
    pub load_per_core: f64,
}

impl Pressure {
    /// Ratios are fractions of capacity. The disk allocation target is 1.0,
    /// while the pressure term starts penalizing filesystem usage above 75%.
    pub fn score(&self, cpu: f64, memory: f64, holds: u64) -> u8 {
        let metrics = [
            (self.cpu, 0.25, 0., 1.),
            (self.memory, 0.40, 0., 1.),
            (self.disk, 0.40, 0., 1.),
            (self.disk, 0.03, 1., 5.),
            (cpu, 0.03, 0., 1.),
            (memory, 0.03, 0., 1.),
            (holds.min(4) as f64 / 4., 0.10, 0., 1.),
        ];
        let (mut best, mut worst) = (0., 0.);
        for (value, weight, ideal, critical) in metrics {
            best += weight * (value - ideal).powi(2);
            worst += weight * (value - critical).powi(2);
        }
        let excess =
            (self.cpu - 0.90).max(0.) + (self.memory - 0.75).max(0.) + (self.disk - 0.75).max(0.);
        let penalty = (-15. * excess - 0.1 * (self.load_per_core - 0.7).max(0.)).exp();
        (100. * worst.sqrt() / (best.sqrt() + worst.sqrt()) * penalty).round() as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires isolated Envoy"]
    async fn reservation_and_ranking_use_the_same_scores() -> Result<(), Box<dyn std::error::Error>>
    {
        use cp_contracts::redis::Key;
        use cp_valkey::Valkey;
        use uuid::Uuid;

        let url = std::env::var("CP_VALKEY_URL")?;
        let endpoint = url::Url::parse(&url)?;
        assert_eq!(endpoint.scheme(), "redis");
        assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
        let db = Valkey::connect(&url, &Default::default()).await?;
        let id = Uuid::new_v4().to_string();
        let key = Key::Ledger(&id).name(&Uuid::new_v4().simple().to_string())?;
        let mut input = Vec::new();
        let mut expected = Vec::new();
        for n in 0..=100_u64 {
            let cpu = n;
            let mem = (n * 7) % 101;
            let disk = (n * 13) % 101;
            let load = n * 20;
            let pressure = Pressure {
                cpu: cpu as f64 / 100.,
                memory: mem as f64 / 100.,
                disk: disk as f64 / 100.,
                load_per_core: load as f64 / 1000.,
            };
            let cpu_usage = (100 - n) as f64 / 100.;
            let mem_usage = n as f64 / 100.;
            let holds = n % 6;
            input.push(serde_json::json!([
                pressure.cpu,
                pressure.memory,
                disk,
                100,
                load,
                cpu_usage,
                mem_usage,
                holds
            ]));
            expected.push(pressure.score(cpu_usage, mem_usage, holds));
        }
        let scores = db
            .eval(
                concat!(
                    include_str!("../store/score.lua"),
                    "
                local out={}
                for i,values in ipairs(cjson.decode(ARGV[1])) do
                    out[i]=host_score(unpack(values))
                end
                return out"
                ),
                &[&key],
                &[&serde_json::to_string(&input)?],
            )
            .await?;
        assert_eq!(redis::from_redis_value::<Vec<u8>>(&scores)?, expected);
        db.close().await?;
        Ok(())
    }

    #[test]
    fn pressure_penalty_and_commitments_change_the_order() {
        let light = Pressure {
            cpu: 0.1,
            memory: 0.15,
            disk: 0.2,
            load_per_core: 0.2,
        };
        let idle = light.score(0., 0., 0);
        let busy = light.score(0.9, 0.9, 4);
        assert!(busy < idle);
        assert_eq!(busy, light.score(0.9, 0.9, 40));
        let hot = Pressure {
            memory: 0.95,
            ..light
        };
        assert!(hot.score(0., 0., 0) < idle / 10);
        let full_disk = Pressure {
            disk: 0.99,
            ..light
        };
        assert!(full_disk.score(0., 0., 0) < idle / 10);
        let loaded = Pressure {
            load_per_core: 3.,
            ..light
        };
        assert!(loaded.score(0., 0., 0) < idle);
    }
}
