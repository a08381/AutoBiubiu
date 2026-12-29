use super::*;

pub(super) struct MutationFailure {
    pub(super) message: String,
    pub(super) definitive: bool,
}

impl From<String> for MutationFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            definitive: false,
        }
    }
}

impl From<&str> for MutationFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl Engine {
    pub(super) async fn mutation(&self, operation: Mutation<'_>) -> Result<Value, String> {
        self.mutation_with_failure(operation)
            .await
            .map_err(|error| error.message)
    }

    pub(super) async fn mutation_with_failure(
        &self,
        operation: Mutation<'_>,
    ) -> Result<Value, MutationFailure> {
        self.assert_running().await?;
        let marker = match &operation {
            Mutation::Claim {
                activity_id,
                task_id,
            } => PendingOperation {
                task_id: Some(task_id.clone()),
                ..PendingOperation::new(PendingKind::Claim, activity_id)
            },
            Mutation::Draw {
                activity_id,
                activity_name,
                before_tickets,
            } => PendingOperation {
                activity_name: activity_name.map(str::to_owned),
                before_tickets: Some(*before_tickets),
                ..PendingOperation::new(PendingKind::Draw, activity_id)
            },
            Mutation::Anniversary {
                task_id,
                task_name,
                before_tickets,
                ..
            } => PendingOperation {
                activity_name: Some("biubiu 周年庆".to_owned()),
                task_id: Some(task_id.clone()),
                task_name: Some((*task_name).to_owned()),
                before_tickets: *before_tickets,
                ..PendingOperation::new(PendingKind::Anniversary, "anniversary")
            },
        };
        {
            let mut run = self.run.lock().await;
            if run.pending.is_some() {
                return Err("存在结果待核对的操作，请先核对记录".into());
            }
            let mut next = run.clone();
            next.pending = Some(json!(marker));
            self.commit_run(&mut run, next).await?;
        }
        let mut service = self.service.lock().await;
        // 写盘或等待客户端期间可能已经停止。此时请求尚未发出，可以安全清除标记。
        if let Err(error) = self.assert_running().await {
            drop(service);
            self.change(|run| run.pending = None).await?;
            return Err(error.into());
        }
        let result = match operation {
            Mutation::Claim {
                activity_id,
                task_id,
            } => service.claim(activity_id, &json!(task_id)).await,
            Mutation::Draw { activity_id, .. } => service.draw(activity_id).await,
            Mutation::Anniversary { request, .. } => {
                service.anniversary_ipc(request.command, request.data).await
            }
        };
        self.publish(service.as_ref());
        drop(service);
        match result {
            Ok(value) => {
                if marker.kind == PendingKind::Draw {
                    let record = PrizeRecord {
                        activity_id: marker
                            .activity_id
                            .map_or(RecordField::Null, RecordField::Value),
                        activity_name: marker
                            .activity_name
                            .map_or(RecordField::Null, RecordField::Value),
                        before_tickets: marker
                            .before_tickets
                            .map_or(RecordField::Null, RecordField::Value),
                        time: RecordField::Value(RecordTime::Milliseconds(now_ms())),
                        inventory_detail_id: serde_json::from_value(
                            value["inventoryDetailId"].clone(),
                        )
                        .map_err(|_| "奖品编号无效，请在官方页面核对")?,
                        prize_name: RecordField::Value(prize_name(&value).to_owned()),
                        result: RecordField::Value(value.clone()),
                        ..PrizeRecord::default()
                    };
                    self.change(|run| run.results.push(record)).await?;
                }
                // 调用方核验服务端状态后才清除 pending。
                Ok(value)
            }
            Err(error) => {
                if error.definitive {
                    self.change(|run| run.pending = None).await?;
                }
                Err(MutationFailure {
                    message: error.message,
                    definitive: error.definitive,
                })
            }
        }
    }
    pub(super) async fn collect(&self, task: &PlannedTask) -> Result<(), String> {
        self.assert_running().await?;
        if let Some(reason) = crate::domain::mobile_task_reason(&json!(task)) {
            return Err(reason.to_owned());
        }
        let id = task.activity_id.as_str();
        let task_id = &task.task_id;
        let mut activity = self.refresh(id).await?;
        check_activity(&activity)?;
        let current = activity["tasks"]
            .as_array()
            .and_then(|ts| ts.iter().find(|t| t["id"] == json!(task_id)))
            .cloned()
            .ok_or("任务已更新，请重新扫描")?;
        if let Some(reason) = crate::domain::mobile_task_reason(&current) {
            return Err(reason.to_owned());
        }
        if current["clickReward"].as_bool() != task.click_reward.value().copied() {
            return Err("任务类型或抽奖奖励已变化，请重新扫描".to_owned());
        }
        if current["status"] != 3 {
            // 与旧 runner 一致，计时达标后允许报告仍处于 status=1 的任务；
            // 部分活动只有 reportTaskFinish 后才更新状态，不能强制等待 status=2。
            if current["status"] != 1 && current["status"] != 2 {
                return Err("任务状态已变化，请重新扫描".to_owned());
            }
            let before_tickets = tickets(&activity)?;
            self.mutation(Mutation::Claim {
                activity_id: id,
                task_id: task_id.clone(),
            })
            .await?;
            let name = task.activity_name.value().map(String::as_str).unwrap_or(id);
            let title = current["title"].as_str().unwrap_or("");
            activity = self.refresh(id).await.map_err(|error| {
                format!("已提交「{title}」的领取请求，但核对失败：{error}。请在官方活动页核对结果")
            })?;
            let confirmed = activity["tasks"]
                .as_array()
                .and_then(|ts| ts.iter().find(|t| t["id"] == json!(task_id)));
            if !claim_confirmed(confirmed, &current, before_tickets, tickets(&activity)?) {
                self.change(|r| {
                    r.pending = Some(json!(PendingOperation {
                        task_id: Some(task_id.clone()),
                        ..PendingOperation::new(PendingKind::ClaimReconcile, id)
                    }))
                })
                .await?;
                return Err(format!(
                    "「{name}」的「{title}」领取后状态未更新，已暂停，请到官方页面核对"
                ));
            }
            self.change(|r| r.pending = None).await?;
            self.log(format!("已领取：{name} / {title}"), "info")
                .await?;
        }
        self.draw_tickets(id, activity).await
    }
    pub(super) async fn draw_tickets(&self, id: &str, mut activity: Value) -> Result<(), String> {
        self.assert_running().await?;
        const DRAW_LIMIT: u64 = 50;
        let budget = tickets(&activity)?.min(DRAW_LIMIT);
        for _ in 0..budget {
            self.assert_running().await?;
            check_activity(&activity)?;
            let before = tickets(&activity)?;
            if before == 0 {
                break;
            }
            let draw = self
                .mutation(Mutation::Draw {
                    activity_id: id,
                    activity_name: activity["name"].as_str(),
                    before_tickets: before,
                })
                .await?;
            if !draw["inventoryDetailId"].is_null() {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let result = self
                    .service
                    .lock()
                    .await
                    .prize(id, &draw["inventoryDetailId"])
                    .await;
                match result {
                    Ok(detail) => {
                        self.change(|r| {
                            if let Some(record) = r.results.last_mut() {
                                if !prize_name(&detail).is_empty() {
                                    record.prize_name =
                                        RecordField::Value(prize_name(&detail).to_owned());
                                }
                                record.detail = RecordField::Value(detail);
                            }
                        })
                        .await?
                    }
                    Err(error) => {
                        let reason = if error.contains("超时") {
                            "奖品详情请求超时"
                        } else if error.contains("编号无效") {
                            "奖品记录编号无效"
                        } else if error.contains("登录") {
                            "登录状态需要确认"
                        } else {
                            "奖品详情暂不可用"
                        };
                        self.log(
                            format!("抽奖成功，{reason}，可到活动页“我的奖励”查看"),
                            "warn",
                        )
                        .await?
                    }
                }
            }
            self.log(
                format!("完成抽奖：{}", activity["name"].as_str().unwrap_or(id)),
                "info",
            )
            .await?;
            // 刷新失败与次数未下降同样保守处理，避免下次开始重复花费未知次数。
            let refreshed = self.refresh(id).await;
            let verified = refreshed
                .as_ref()
                .ok()
                .and_then(|a| tickets(a).ok())
                .is_some_and(|n| n < before);
            if !verified {
                let inventory_detail_id = self
                    .run
                    .lock()
                    .await
                    .results
                    .last()
                    .and_then(|record| record.inventory_detail_id.value())
                    .cloned();
                self.change(|r| {
                    r.pending = Some(json!(PendingOperation {
                        before_tickets: Some(before),
                        inventory_detail_id,
                        ..PendingOperation::new(PendingKind::DrawReconcile, id)
                    }))
                })
                .await?;
                return Err(
                    "抽奖返回后剩余次数未确认，已暂停，请在官方页面核对奖品和次数".to_owned(),
                );
            }
            self.change(|r| r.pending = None).await?;
            activity = refreshed?;
        }
        let remaining = tickets(&activity)?;
        if budget == DRAW_LIMIT && remaining > 0 {
            self.log(
                format!(
                    "本次已达 {DRAW_LIMIT} 次抽奖上限，仍有 {remaining} 次可用，请在活动页核对"
                ),
                "warn",
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn shutdown_command(
        &self,
        args: &'static [&'static str],
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            self.shutdown_commands.lock().unwrap().push(args);
            Ok(())
        }
        #[cfg(all(windows, not(test)))]
        {
            let system_root = std::env::var_os("SystemRoot").ok_or("无法定位 Windows 系统目录")?;
            let output = tokio::process::Command::new(
                std::path::PathBuf::from(system_root).join("System32/shutdown.exe"),
            )
            .args(args)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .output()
            .await
            .map_err(|e| format!("调用 shutdown.exe 失败：{e}"))?;
            if args == ["/a"]
                && output.status.code()
                    == Some(windows_sys::Win32::Foundation::ERROR_NO_SHUTDOWN_IN_PROGRESS as i32)
            {
                return Ok(());
            }
            if !output.status.success() {
                return Err(format!(
                    "shutdown.exe 返回 {}：{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Ok(())
        }
        #[cfg(all(not(windows), not(test)))]
        Err("自动关机仅支持 Windows".into())
    }
}
