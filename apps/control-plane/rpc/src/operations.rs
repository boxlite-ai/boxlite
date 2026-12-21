//! Typed operations on the same multiplexed channel as create and events.
use crate::Connection;
use cp_contracts::rpc::{Call, CapacityAck, CapacityBatch, Control, Event, Item, Method, Reply};
use std::{collections::HashMap, io};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected Runner reply")
}

impl Connection {
    async fn checked(&self, call: Call) -> io::Result<Reply> {
        let reply = self.call(call).await?;
        if !reply.error.is_empty() || reply.server_error != 0 {
            return Err(invalid());
        }
        Ok(reply)
    }

    /// Match each original attempt, even if the Runner returns results out of order.
    /// UNKNOWN and EXPIRED remain explicit outcomes. Neither permits a new submission.
    pub async fn get_results(&self, items: Vec<Item>) -> io::Result<Vec<Event>> {
        if items.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut indices = HashMap::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let r = item
                .reservation
                .as_ref()
                .ok_or(io::ErrorKind::InvalidInput)?;
            let key = (r.org_id.clone(), r.operation_id.clone(), r.attempt_no);
            if indices.insert(key, i).is_some() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        let reply = self
            .checked(Call {
                method: Method::GetResults as i32,
                items,
                ..Default::default()
            })
            .await?;
        let mut ordered = vec![None; indices.len()];
        for event in reply.events {
            let key = (
                event.org_id.clone(),
                event.operation_id.clone(),
                event.attempt_no,
            );
            let index = indices.remove(&key).ok_or_else(invalid)?;
            ordered[index] = Some(event);
        }
        ordered.into_iter().map(|e| e.ok_or_else(invalid)).collect()
    }

    async fn routed(&self, method: Method, item: Item, expected: &str) -> io::Result<Event> {
        let org = item
            .route
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?
            .org_id
            .clone();
        let mut reply = self
            .checked(Call {
                method: method as i32,
                items: vec![item],
                ..Default::default()
            })
            .await?;
        let event = reply.events.pop().ok_or_else(invalid)?;
        if !reply.events.is_empty() || event.org_id != org || event.status != expected {
            return Err(invalid());
        }
        Ok(event)
    }

    pub async fn exec(&self, item: Item) -> io::Result<Event> {
        self.routed(Method::Exec, item, "EXECUTED").await
    }

    pub async fn stop(&self, item: Item) -> io::Result<Event> {
        self.routed(Method::Stop, item, "STOPPED").await
    }

    pub async fn control(&self, decision: Control) -> io::Result<()> {
        self.checked(Call {
            method: Method::Control as i32,
            control: Some(decision),
            ..Default::default()
        })
        .await?;
        Ok(())
    }

    /// The durable journal must still check the returned position against its own high-water mark.
    pub async fn report_capacity(&self, batch: CapacityBatch) -> io::Result<CapacityAck> {
        let identity = (
            batch.runner_id.clone(),
            batch.host_epoch,
            batch.ledger_epoch,
            batch.stream_epoch,
        );
        let ack = self
            .checked(Call {
                method: Method::ReportCapacity as i32,
                capacity_batch: Some(batch),
                ..Default::default()
            })
            .await?
            .capacity_ack
            .ok_or_else(invalid)?;
        if (
            ack.runner_id.clone(),
            ack.host_epoch,
            ack.ledger_epoch,
            ack.stream_epoch,
        ) != identity
        {
            return Err(invalid());
        }
        Ok(ack)
    }
}
