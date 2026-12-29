use super::*;

impl Engine {
    pub(super) async fn accelerate(
        &self,
        group: &TaskGroup,
        mut pending: Vec<PlannedTask>,
        kind: AccessKind,
        click_tasks: &mut VecDeque<PlannedTask>,
        stop_after: Option<&Notify>,
    ) -> Result<bool, String> {
        self.assert_running().await?;
        let (id, platform) = group_game(group);
        let category = match kind {
            AccessKind::LimitedFree => "限免时段",
            AccessKind::FreeCatalog => "免费目录",
            AccessKind::Member => "会员有效",
        };
        self.log(
            format!(
                "开始加速 {}（{} · {category}）",
                group
                    .game_name
                    .value()
                    .map(String::as_str)
                    .unwrap_or("游戏"),
                crate::domain::platform_name(platform)
            ),
            "info",
        )
        .await?;
        self.change(|r| {
            let mut active = group.clone();
            active.tasks = pending.clone();
            active.access = RecordField::Value(kind);
            r.group = Some(active);
            r.elapsed = 0.0;
            r.owned_game_id = Some(id);
        })
        .await?;
        let (previous, monitor) = {
            let mut service = self.service.lock().await;
            self.assert_running().await?;
            service
                .start_game(id, group.area_id.value().copied(), platform)
                .await?
        };
        let area = group
            .area_id
            .value()
            .copied()
            .or_else(|| previous["areaId"].as_i64());
        if !crate::domain::acceleration_matches(&previous, id, platform, area) {
            return Err("客户端返回的加速游戏、平台或区服与任务不符".to_owned());
        }
        let mut clock = AccelerationClock {
            monitor,
            id,
            platform,
            area,
            previous,
            wall: now_ms(),
            mono: Instant::now(),
            elapsed: 0.0,
            total_before: self.run.lock().await.accelerated_seconds_total,
        };
        let mut completed = true;
        while !pending.is_empty() {
            self.assert_running().await?;
            if let Some(task) = click_tasks.pop_front() {
                completed &= self.collect_during_acceleration(&task, &mut clock).await?;
            } else {
                if let Some(stop_after) = stop_after {
                    tokio::select! {
                        _ = tokio::time::sleep(self.tick.saturating_sub(clock.mono.elapsed())) => {},
                        _ = self.wake.notified() => {},
                        _ = stop_after.notified() => {
                            self.sample_acceleration(&mut clock).await?;
                            return Ok(completed);
                        },
                    }
                } else {
                    tokio::select! {
                        _ = tokio::time::sleep(self.tick.saturating_sub(clock.mono.elapsed())) => {},
                        _ = self.wake.notified() => {},
                    }
                }
            }
            self.sample_acceleration(&mut clock).await?;
            for i in (0..pending.len()).rev() {
                if clock.elapsed < pending[i].seconds.as_f64().unwrap() + self.buffer {
                    continue;
                }
                if group.anniversary.value() != Some(&true) {
                    completed &= self
                        .collect_during_acceleration(&pending[i], &mut clock)
                        .await?;
                }
                pending.remove(i);
            }
        }
        Ok(completed)
    }
    pub(super) async fn sample_acceleration(
        &self,
        clock: &mut AccelerationClock,
    ) -> Result<(), String> {
        self.assert_running().await?;
        let current = clock.monitor.read().await?;
        let wall = now_ms();
        let mono = Instant::now();
        if !crate::domain::acceleration_matches(&current, clock.id, clock.platform, clock.area) {
            return Err(ACCELERATION_CHANGED.to_owned());
        }
        let checkpoint = clock.elapsed as u64 / 30;
        clock.elapsed += valid_interval(
            &clock.previous,
            &current,
            (wall - clock.wall) as f64,
            mono.duration_since(clock.mono).as_secs_f64() * 1000.0,
            clock.id,
            15000.0_f64.max(self.tick.as_secs_f64() * 2000.0),
        );
        clock.wall = wall;
        clock.mono = mono;
        clock.previous = current;
        let update = |r: &mut RunState| {
            r.elapsed = clock.elapsed;
            r.accelerated_seconds_total = clock.total_before + clock.elapsed;
        };
        if clock.elapsed as u64 / 30 != checkpoint {
            return self.change(update).await;
        }
        update(&mut *self.run.lock().await);
        Ok(())
    }
    pub(super) async fn collect_during_acceleration(
        &self,
        task: &PlannedTask,
        clock: &mut AccelerationClock,
    ) -> Result<bool, String> {
        // 采样独立于活动请求。停止时仍等已发出的请求完成核对，不能丢弃领取或抽奖的 future。
        let done = Notify::new();
        let collect = async {
            let result = self.collect(task).await;
            done.notify_one();
            result
        };
        let monitor = async {
            loop {
                tokio::select! {
                    _ = done.notified() => return Ok(()),
                    _ = tokio::time::sleep(self.tick.saturating_sub(clock.mono.elapsed())) => {}
                }
                if let Err(error) = self.sample_acceleration(clock).await {
                    SAMPLE_FAILED.with(|failed| failed.set(true));
                    return Err(error);
                }
            }
        };
        let (result, monitored) = SAMPLE_FAILED
            .scope(std::cell::Cell::new(false), async {
                tokio::join!(collect, monitor)
            })
            .await;
        if result.is_err() && self.run.lock().await.pending.is_some() {
            return result.map(|_| true);
        }
        monitored?;
        let Err(error) = result else {
            return Ok(true);
        };
        if self.assert_running().await.is_err() {
            return Err(error);
        }
        self.log(
            format!(
                "任务领取失败：{}；{error}",
                task.title.value().map(String::as_str).unwrap_or("")
            ),
            "warn",
        )
        .await?;
        Ok(false)
    }
}
