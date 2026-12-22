use super::*;

impl Engine {
    pub async fn dispatch(self: &Arc<Self>, action: &str, payload: Value) -> Result<Value, String> {
        if !payload.is_object() || payload.to_string().len() > 100_000 {
            return Err("请求内容无效或过大".to_owned());
        }
        validate_dispatch_contract(action, &payload)?;
        if action == crate::ipc::STOP {
            self.stop().await?;
            return Ok(json!({"ok":true}));
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err("工具正在退出".to_owned());
        }
        let _gate = self
            .gate
            .try_lock()
            .map_err(|_| "正在处理请求，请稍候".to_owned())?;
        if action == crate::ipc::APP_SETTINGS {
            let settings: AppSettings =
                serde_json::from_value(payload).map_err(|_| "应用设置格式无效".to_owned())?;
            self.storage
                .write("app-settings.json", &json!(settings))
                .await?;
            *self.app_settings.lock().unwrap() = settings;
            return Ok(json!({"ok":true}));
        }
        if action == crate::ipc::CANCEL_SHUTDOWN {
            if self.pending_shutdown().is_some() {
                self.shutdown_command(&["/a"]).await?;
                *self.shutdown_at.lock().unwrap() = None;
            }
            return Ok(json!({"ok":true}));
        }
        if self.busy.load(Ordering::SeqCst) {
            return Err("请先停止任务，再修改配置或刷新活动".to_owned());
        }
        *self.operation.lock().unwrap() = Some(action.to_owned());
        let _operation = Operation(&self.operation);
        match action {
            crate::ipc::START | crate::ipc::ANNIVERSARY_START => {
                if self.pending_shutdown().is_some() {
                    return Err("请先取消自动关机，再启动任务".to_owned());
                }
                let anniversary = action == crate::ipc::ANNIVERSARY_START;
                let auto_click = !anniversary && payload["autoClickTasks"] == true;
                let queue = if anniversary {
                    Queue::Anniversary(AnniversaryOptions::parse(payload)?)
                } else {
                    let ids: Vec<String> = serde_json::from_value(payload["ids"].clone())
                        .map_err(|_| "活动编号格式无效".to_owned())?;
                    let cache = self.cached.lock().unwrap();
                    let entries = cache["activities"].as_array().ok_or("活动缓存格式无效")?;
                    if ids.is_empty()
                        || ids.len() > 500
                        || ids.iter().any(|id| !entries.iter().any(|a| a["id"] == *id))
                    {
                        return Err("请选择有效活动".to_owned());
                    }
                    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
                        return Err("活动编号重复".to_owned());
                    }
                    Queue::Activities(ids)
                };
                let run = self.run.lock().await;
                if run.pending.is_some() {
                    return Err("有操作结果待核对，请先核对记录".to_owned());
                }
                if run.owned_game_id.is_some() {
                    return Err("请先停止上次遗留的加速".to_owned());
                }
                drop(run);
                let lease = Lease::acquire(self.port.load(Ordering::SeqCst))?;
                self.cancelled.store(false, Ordering::SeqCst);
                self.change(|r| {
                    r.status = RunStatus::Starting;
                    r.day = day_key(now_ms());
                    r.message = "正在读取服务器状态".to_owned();
                    r.selected_ids = match &queue {
                        Queue::Activities(ids) => ids.clone(),
                        Queue::Anniversary(_) => Vec::new(),
                    };
                    r.anniversary = anniversary;
                    r.auto_click_tasks = auto_click;
                    r.plan = None;
                    r.membership_earned = None;
                    r.started_at = Some(now_ms());
                    r.group = None;
                    r.elapsed = 0.0;
                    r.accelerated_seconds_total = 0.0;
                })
                .await?;
                self.busy.store(true, Ordering::SeqCst);
                let engine = Arc::clone(self);
                *self.worker.lock().await = Some(tokio::spawn(async move {
                    let _busy = Busy(&engine.busy);
                    let work = async {
                        let completed = engine.run_worker(queue).await;
                        drop(lease);
                        if completed
                            && !anniversary
                            && !engine.cancelled.load(Ordering::SeqCst)
                            && !engine.closing.load(Ordering::SeqCst)
                            && engine
                                .app_settings
                                .lock()
                                .unwrap()
                                .shutdown_after_completion
                        {
                            let result: Result<(), String> = async {
                                engine
                                    .log("本轮执行结束，准备在 30 秒后自动关机", "info")
                                    .await?;
                                if engine.cancelled.load(Ordering::SeqCst)
                                    || engine.closing.load(Ordering::SeqCst)
                                    || !engine
                                        .app_settings
                                        .lock()
                                        .unwrap()
                                        .shutdown_after_completion
                                {
                                    return Ok(());
                                }
                                let shutdown_at = now_ms() + 30_000;
                                engine.shutdown_command(&["/s", "/t", "30"]).await?;
                                *engine.shutdown_at.lock().unwrap() = Some(shutdown_at);
                                Ok(())
                            }
                            .await;
                            if let Err(error) = result {
                                let _ = engine
                                    .change(|r| {
                                        r.status = RunStatus::Error;
                                        r.message = format!("自动关机失败：{error}");
                                    })
                                    .await;
                                let _ = engine.log(format!("自动关机失败：{error}"), "error").await;
                            }
                        }
                    };
                    if AssertUnwindSafe(work).catch_unwind().await.is_err() {
                        let mut run = engine.run.lock().await;
                        run.status = RunStatus::Error;
                        run.group = None;
                        run.message = "任务队列异常中断，请检查加速状态和待核对记录".to_owned();
                        if let Err(error) = engine.storage.write("run.json", &json!(*run)).await {
                            run.message = format!("任务队列异常中断，保存执行状态失败：{error}");
                        }
                    }
                }));
                Ok(json!({"ok":true}))
            }
            crate::ipc::RECONCILE => {
                if payload["confirmed"] != true {
                    return Err("请先在官方页面核对操作结果".to_owned());
                }
                self.change(|r| r.pending = None).await?;
                self.log("用户已核对上次操作结果，允许重新读取服务器状态", "info")
                    .await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::STOP_OWNED => {
                if self.run.lock().await.owned_game_id.is_none() {
                    return Err("没有记录到由工具启动的加速".to_owned());
                }
                self.stop_owned().await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::RELEASE_OWNED => {
                if payload["confirmed"] != true {
                    return Err("请先确认已在客户端停止加速".into());
                }
                let id = payload["gameId"]
                    .as_i64()
                    .filter(|id| *id > 0)
                    .ok_or("游戏编号无效")?;
                if self.run.lock().await.owned_game_id != Some(id) {
                    return Err("遗留加速记录已变化，请重新核对".into());
                }
                self.change(|r| {
                    r.owned_game_id = None;
                    r.cleanup_error = None;
                    if r.pending.is_none() {
                        r.status = RunStatus::Stopped;
                        r.message = format!("已手动确认游戏 {id} 的加速已停止");
                    }
                })
                .await?;
                self.service.lock().await.set_owned_game(None);
                Ok(json!({"ok":true}))
            }
            _ => {
                if action == crate::ipc::CLIENT_SETTINGS {
                    let run = self.run.lock().await;
                    if run.pending.is_some() || run.owned_game_id.is_some() {
                        return Err("请先核对待确认记录并停止遗留加速，再修改客户端设置".into());
                    }
                }
                if action == crate::ipc::CONNECT {
                    self.log("开始连接 biubiu 客户端", "info").await?;
                }
                let mut service = self.service.lock().await;
                let result = service.action(action, &payload).await;
                if action == crate::ipc::CLIENT_SETTINGS && result.is_ok() {
                    let port = service.snapshot()["clientSettings"]["debugPort"]
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0)
                        .ok_or("客户端设置未返回有效端口")?;
                    // 配置保存与下一次任务租约使用同一端口，整个更新仍在 gate 内。
                    self.port.store(port, Ordering::SeqCst);
                }
                self.publish(service.as_ref());
                drop(service);
                if action == crate::ipc::CONNECT {
                    let (message, level) = match &result {
                        Ok(_) => ("biubiu 客户端连接成功".to_owned(), "info"),
                        Err(error) => (format!("连接 biubiu 客户端失败：{error}"), "error"),
                    };
                    if let Err(log_error) = self.log(message, level).await {
                        return Err(match result {
                            Ok(_) => format!("客户端已连接，但连接日志写入失败：{log_error}"),
                            Err(error) => format!("{error}；连接日志写入失败：{log_error}"),
                        });
                    }
                }
                result
            }
        }
    }
    pub async fn stop(&self) -> Result<(), String> {
        if self.busy.load(Ordering::SeqCst) {
            self.cancelled.store(true, Ordering::SeqCst);
            self.wake.notify_one();
            self.change(|r| {
                if matches!(r.status, RunStatus::Starting | RunStatus::Running) {
                    r.status = RunStatus::Stopping;
                }
            })
            .await?;
        }
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        self.closing.store(true, Ordering::SeqCst);
        let mut failure = self.stop().await.err();
        let _gate = self.gate.lock().await;
        // 即使状态落盘失败，也要等待已发出的请求并尝试停止自有加速。
        if let Err(error) = self.stop().await {
            failure.get_or_insert(error);
        }
        if let Some(worker) = self.worker.lock().await.take() {
            if let Err(error) = worker.await {
                failure.get_or_insert(format!("任务队列异常：{error}"));
            }
        }
        if let Err(error) = self.stop_owned().await {
            failure.get_or_insert(error);
        }
        if let Err(error) = self.change(|_| {}).await {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }
    pub(super) async fn stop_owned(&self) -> Result<(), String> {
        let id = self.run.lock().await.owned_game_id;
        if let Some(id) = id {
            let result = self.service.lock().await.stop_game(id).await;
            match result {
                Ok(()) => {
                    self.change(|r| {
                        r.owned_game_id = None;
                        r.cleanup_error = None;
                    })
                    .await?
                }
                Err(error) => {
                    self.change(|r| {
                        r.cleanup_error = Some(error.clone());
                        r.status = RunStatus::Error;
                        r.message = format!("请检查客户端加速状态：{error}");
                    })
                    .await?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    pub(super) async fn refresh(&self, id: &str) -> Result<Value, String> {
        let mut service = self.service.lock().await;
        let result = service.refresh(id).await;
        self.publish(service.as_ref());
        result
    }
}
