use super::*;

// Recurrences must remain readable by the same four-digit year parser.
fn next_tick(now: i64, delta: i64) -> Result<i64, RpcError> {
    now.checked_add(delta)
        .filter(|v| (-62_167_219_200_000..=253_402_300_799_999).contains(v))
        .ok_or_else(|| RpcError::invalid_params("next tick outside supported date range"))
}

impl Store {
    pub(super) fn timers(&mut self, method: &str, args: Value) -> R {
        let now = next_tick(self.clock.now_ms(), 0)?;
        let stamp = fmt_time(now);
        if method == "clock/now" {
            return Ok(json!({"now":stamp,"epoch_ms":now}));
        }
        #[derive(Deserialize)]
        struct Request {
            project_id: String,
            task: Option<String>,
            every_seconds: Option<i64>,
            id: Option<String>,
        }
        let req: Request = p(args)?;
        let pid = req.project_id;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = match method {
            "clock/every" => {
                Self::project_json(&tx, &pid)?;
                let task = req
                    .task
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty() && t.len() <= 512)
                    .ok_or_else(|| RpcError::invalid_params("task must contain 1 to 512 bytes"))?;
                let seconds = req
                    .every_seconds
                    .filter(|s| (1..=31536000).contains(s))
                    .ok_or_else(|| {
                        RpcError::invalid_params("every_seconds must be 1 to 31536000")
                    })?;
                let id = new_id("timer");
                let next = next_tick(now, seconds * 1000)?;
                tx.execute(
                    "INSERT INTO timers(id,project_id,task,period_ms,due) VALUES (?,?,?,?,?)",
                    params![id, pid, task, seconds * 1000, next],
                )?;
                json!({"id":id,"next_at":fmt_time(next)})
            }
            "clock/cancel" => {
                let id = req
                    .id
                    .ok_or_else(|| RpcError::invalid_params("missing id"))?;
                let count = tx.execute(
                    "DELETE FROM timers WHERE project_id=? AND id=?",
                    params![pid, id],
                )?;
                json!({"cancelled":count==1})
            }
            _ => {
                let take = method == "clock/take";
                let mut stmt = tx.prepare_cached(
                    "SELECT id,task,period_ms,due FROM timers
                    WHERE project_id=? AND due<=? ORDER BY due,id LIMIT ?",
                )?;
                let mut rows = stmt.query(params![
                    pid,
                    if take { now } else { i64::MAX },
                    if take { 8 } else { -1 }
                ])?;
                let mut tasks = Vec::new();
                let mut updates = Vec::new();
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    let task: String = row.get(1)?;
                    let period: i64 = row.get(2)?;
                    let due: i64 = row.get(3)?;
                    tasks.push(json!({"id":id,"task":task,"every_seconds":period/1000,"due_at":fmt_time(due)}));
                    if take {
                        // Coalesce missed ticks without shifting the original cadence.
                        updates.push((
                            id,
                            next_tick(now, period - (now - due).rem_euclid(period)).ok(),
                        ));
                    }
                }
                drop(rows);
                for (id, next) in updates {
                    if let Some(next) = next {
                        tx.execute("UPDATE timers SET due=? WHERE id=?", params![next, id])?;
                    } else {
                        // Delivered its last representable tick. Do not roll back
                        // the other tasks in this batch or deliver it twice.
                        tx.execute("DELETE FROM timers WHERE id=?", params![id])?;
                    }
                }
                let next: Option<i64> = tx.query_row(
                    "SELECT min(due) FROM timers WHERE project_id=?",
                    [&pid],
                    |r| r.get(0),
                )?;
                json!({"now":stamp,"tasks":tasks,"wait_ms":next.map(|v|v.saturating_sub(now).max(0))})
            }
        };
        tx.commit()?;
        Ok(result)
    }
}
