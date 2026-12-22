use crate::Error;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;

#[derive(Debug, Clone, Copy)]
pub struct BatchPolicy {
    pub max_rows: usize,
    pub max_wait: Duration,
}

impl Default for BatchPolicy {
    fn default() -> Self {
        Self {
            max_rows: 32,
            max_wait: Duration::from_millis(8),
        }
    }
}

impl BatchPolicy {
    /// Wait for one result before borrowing a connection, then drain ready items only.
    pub async fn next<T>(&self, queue: &mut Receiver<T>) -> Result<Option<Vec<T>>, Error> {
        if self.max_rows == 0 {
            return Err(Error::InvalidConfig);
        }
        let Some(first) = queue.recv().await else {
            return Ok(None);
        };
        let start = Instant::now();
        let mut rows = vec![first];
        while rows.len() < self.max_rows && start.elapsed() < self.max_wait {
            let Ok(row) = queue.try_recv() else { break };
            rows.push(row);
        }
        Ok(Some(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn lone_row_has_no_batch_delay_and_backlog_is_bounded() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let policy = BatchPolicy {
            max_rows: 2,
            max_wait: Duration::from_secs(60),
        };
        tx.try_send(1).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), policy.next(&mut rx))
                .await
                .unwrap()
                .unwrap(),
            Some(vec![1])
        );
        for x in 2..=4 {
            tx.try_send(x).unwrap();
        }
        drop(tx);
        assert_eq!(policy.next(&mut rx).await.unwrap(), Some(vec![2, 3]));
        assert_eq!(policy.next(&mut rx).await.unwrap(), Some(vec![4]));
        assert_eq!(policy.next(&mut rx).await.unwrap(), None);
    }
}
