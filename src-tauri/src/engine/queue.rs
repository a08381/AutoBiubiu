use super::*;

impl Engine {
    pub(super) async fn run_worker(&self, queue: Queue) -> bool {
        let mut start = None;
        let mut result = match queue {
            Queue::Activities(ids) => self.prepare_execute(&ids, &mut start).await,
            Queue::Anniversary(options) => self.execute_anniversary(options, &mut start).await,
        };
        if let Err(error) = self.stop_owned().await {
            let cleanup = format!("停止或保存加速状态失败：{error}");
            result = Err(match result {
                Err(original) => format!("{original}。{cleanup}"),
                Ok(_) => cleanup,
            });
        }
        self.publish(self.service.lock().await.as_ref());
        let failure = result.as_ref().err().cloned();
        match self.finish_run(start, result).await {
            Ok(completed) => completed,
            Err(error) => {
                let mut run = self.run.lock().await;
                run.status = RunStatus::Error;
                let storage = format!("保存执行状态失败：{error}");
                run.message = match failure {
                    Some(original) => format!("{original}。{storage}"),
                    None => storage,
                };
                false
            }
        }
    }

    pub(super) async fn begin_run(
        &self,
        plan: Option<Plan>,
        message: &str,
    ) -> Result<RunStart, String> {
        self.assert_running().await?;
        let expires_at = self.read_queue_membership().await?;
        self.assert_running().await?;
        self.change(|r| {
            r.status = RunStatus::Running;
            r.plan = plan;
            r.message = message.to_owned();
        })
        .await?;
        let run = self.run.lock().await;
        Ok(RunStart {
            time: run.started_at.unwrap_or_else(now_ms),
            expires_at,
            result_count: run.results.len(),
        })
    }

    pub(super) async fn prepare_execute(
        &self,
        ids: &[String],
        start: &mut Option<RunStart>,
    ) -> Result<(bool, String), String> {
        self.assert_running().await?;
        {
            let mut service = self.service.lock().await;
            service.connect_session(&ids[0]).await?;
            // 启动流程绕过 action 分发，连接状态也要立即进入桌面快照。
            self.publish(service.as_ref());
        }
        self.assert_running().await?;
        let current = self.service.lock().await.status().await?;
        if current["active"] == true {
            return Err(format!(
                "客户端正在加速 {}，请先停止后再运行任务队列",
                current["gameName"].as_str().unwrap_or("游戏")
            ));
        }
        for id in ids {
            self.assert_running().await?;
            self.refresh(id).await?;
        }
        let cache = self.cached.lock().unwrap().clone();
        let activities = cache["activities"].as_array().ok_or("活动列表无效")?;
        let mappings: MappingCache = serde_json::from_value(cache["mappings"].clone())
            .map_err(|_| "游戏映射缓存格式无效")?;
        let plan = build_plan_from_cache(activities, &mappings, Some(ids), now_ms());
        let groups = &plan.groups;
        if groups.is_empty()
            && !activities.iter().any(|a| {
                ids.iter().any(|id| a["id"] == *id)
                    && check_activity(a).is_ok()
                    && a["tickets"].as_f64().unwrap_or(0.0) > 0.0
            })
        {
            return Err("所选活动没有可运行任务或可用抽奖次数".to_owned());
        }
        *start = Some(self.begin_run(Some(plan.clone()), "正在执行").await?);
        self.log(format!("开始执行 {} 组游戏任务", groups.len()), "info")
            .await?;
        // 已经可以领取的任务和现有抽奖次数不需要加速，也可能发放会员时长。
        let mut pending = Vec::new();
        let mut completed = true;
        for group in groups {
            let (tasks, verified) = self.prepare_group(group).await?;
            completed &= verified;
            if !tasks.is_empty() {
                let mut group = group.clone();
                group.seconds = serde_json::Number::from_f64(group_seconds(&tasks)).unwrap();
                group.tasks = tasks;
                pending.push(group);
            }
        }
        let auto_click_tasks = self.run.lock().await.auto_click_tasks;
        let mut click_tasks = VecDeque::new();
        for id in ids {
            self.assert_running().await?;
            let activity = self.refresh(id).await?;
            if check_activity(&activity).is_err() {
                continue;
            }
            if auto_click_tasks {
                let mut seen = HashSet::new();
                for task in activity["tasks"].as_array().ok_or("活动任务列表无效")? {
                    if task["clickReward"] == true
                        && matches!(task["status"].as_i64(), Some(1 | 2))
                        && seen.insert(&task["id"])
                    {
                        click_tasks.push_back(
                            serde_json::from_value::<PlannedTask>(json!({
                                "key":format!("{id}:{}", crate::domain::value_id(&task["id"])),
                                "seconds":0, "activityId":id, "activityName":activity["name"],
                                "taskId":task["id"], "title":task["title"], "clickReward":true
                            }))
                            .map_err(|_| "点击任务格式无效，请刷新活动")?,
                        );
                    }
                }
            }
            self.draw_tickets(id, activity).await?;
        }
        completed &= self.execute_pending(&mut pending, click_tasks).await?;
        let message = if pending.is_empty() {
            "本轮执行结束，请查看任务与奖品记录".to_owned()
        } else {
            format!(
                "本轮执行结束：未确认有效会员时长，{} 组未确认免费可用的任务暂未执行",
                pending.len()
            )
        };
        Ok((completed && pending.is_empty(), message))
    }

    pub(super) async fn finish_run(
        &self,
        start: Option<RunStart>,
        mut result: Result<(bool, String), String>,
    ) -> Result<bool, String> {
        let (acceleration, result_count) = {
            let run = self.run.lock().await;
            (run.accelerated_seconds_total, run.results.len())
        };
        // 停止后只核对会员到期时间；保留 pending，禁止重发领取或抽奖。
        let start =
            start.filter(|s| result.is_ok() || acceleration > 0.0 || result_count > s.result_count);
        let end = if start.is_some() {
            self.read_queue_membership().await?
        } else {
            None
        };
        if result.is_ok() {
            result = self.assert_running().await.and(result);
        }
        let (status, level, complete, mut message) = match result {
            Ok((complete, message)) => (
                RunStatus::Completed,
                if complete { "info" } else { "warn" },
                complete,
                message,
            ),
            Err(error) if error == STOPPED && self.cancelled.load(Ordering::SeqCst) => {
                (RunStatus::Stopped, "info", false, error)
            }
            Err(error) => (RunStatus::Error, "error", false, error),
        };
        let mut membership_message = None;
        self.change(|r| {
            r.status = status;
            r.group = None;
            if let Some(s) = start {
                let results = r.results.get(s.result_count..).unwrap_or_default();
                let valid_before = s.expires_at.filter(|before| *before > s.time);
                let (seconds, summary) = if let (Some(before), Some(after)) = (valid_before, end) {
                    let seconds = membership_earned_seconds(before, after);
                    let duration = membership_duration(seconds);
                    let text = if status == RunStatus::Completed {
                        format!("活动完成！你本次运行共获得 {duration}会员时长")
                    } else {
                        format!("会员增加 {duration}")
                    };
                    (seconds, text)
                } else {
                    let seconds = confirmed_prize_seconds(results);
                    let text = if seconds > 0 {
                        format!("按本轮已发放奖品记录会员 {} 分钟", seconds / 60)
                    } else {
                        "会员增量暂未确认".to_owned()
                    };
                    (seconds, text)
                };
                if status == RunStatus::Completed {
                    membership_message = Some(summary);
                } else {
                    message = format!(
                        "{message}。本轮已核验加速 {} 秒，{summary}",
                        acceleration as u64
                    );
                }
                let now = now_ms();
                let time = if day_key(now) == day_key(s.time) {
                    now
                } else {
                    s.time
                };
                r.duration_history.push(DurationHistoryRecord {
                    time,
                    membership_seconds: seconds.into(),
                    acceleration_seconds: RecordField::Value(
                        serde_json::Number::from_f64(acceleration).unwrap(),
                    ),
                    extra: Default::default(),
                });
            }
            r.message = message.to_owned();
            r.membership_earned = membership_message.clone();
        })
        .await?;
        if let Some(summary) = membership_message {
            self.log(summary, "info").await?;
        }
        self.log(message, level).await?;
        Ok(complete)
    }

    pub(super) async fn queue_membership(&self) -> Result<Option<i64>, String> {
        self.assert_running().await?;
        let membership = self.read_queue_membership().await?;
        self.assert_running().await?;
        Ok(membership.filter(|end| *end > now_ms()))
    }

    pub(super) async fn read_queue_membership(&self) -> Result<Option<i64>, String> {
        let result = {
            let mut service = self.service.lock().await;
            let result = service.refresh_membership().await;
            self.publish(service.as_ref());
            result
        };
        match result {
            Ok(snapshot) => Ok(snapshot["expiresAt"].as_i64()),
            Err(error) => {
                self.log(
                    format!("会员状态刷新失败，未确认有效会员时长：{error}"),
                    "warn",
                )
                .await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn execute_pending(
        &self,
        pending: &mut Vec<TaskGroup>,
        mut click_tasks: VecDeque<PlannedTask>,
    ) -> Result<bool, String> {
        let mut completed = true;
        let mut membership = if pending.is_empty() {
            None
        } else {
            self.queue_membership().await?
        };
        let mut catalog = None;
        let mut access_by_game = HashMap::new();
        while !pending.is_empty() {
            self.assert_running().await?;
            if membership.is_some_and(|end| end <= now_ms()) {
                // 上一组可能已获得时长；旧的到期时间不能用来判断续期结果。
                membership = self.queue_membership().await?;
            }
            let choice = if let Some(end) = membership.filter(|end| *end > now_ms()) {
                Some((0, QueueAccess::Member(end)))
            } else {
                let catalog = match &catalog {
                    Some(ids) => ids,
                    None => {
                        let result = self.service.lock().await.free_catalog().await;
                        let ids = match result {
                            Ok(ids) => ids,
                            Err(error) => {
                                self.log(
                                    format!(
                                        "免费游戏库读取失败，仅尝试有明确限免时段的游戏：{error}"
                                    ),
                                    "warn",
                                )
                                .await?;
                                HashSet::new()
                            }
                        };
                        catalog.insert(ids)
                    }
                };
                for group in pending.iter() {
                    self.assert_running().await?;
                    let (id, platform) = group_game(group);
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        access_by_game.entry((id, platform))
                    {
                        let result = self
                            .service
                            .lock()
                            .await
                            .free_access(id, platform, catalog.contains(&id))
                            .await;
                        let access = match result {
                            Ok(access) => access,
                            Err(error) => {
                                self.log(
                                    format!(
                                        "无法确认 {} 的免费资格：{error}",
                                        group
                                            .game_name
                                            .value()
                                            .map(String::as_str)
                                            .unwrap_or("游戏")
                                    ),
                                    "warn",
                                )
                                .await?;
                                FreeAccess::Unconfirmed
                            }
                        };
                        entry.insert(access);
                    }
                }
                let now = now_ms();
                let mut free = None;
                let mut limited = None;
                for (index, group) in pending.iter().enumerate() {
                    let access = access_by_game[&group_game(group)];
                    let required = group.seconds.as_f64().unwrap() + self.buffer;
                    match access.kind(now, required) {
                        Some("limited-free") => {
                            limited = Some((index, QueueAccess::Free(access)));
                            break;
                        }
                        Some("free-catalog") if free.is_none() => {
                            free = Some((index, QueueAccess::Free(access)))
                        }
                        _ => {}
                    }
                }
                limited.or(free)
            };
            let Some((index, access)) = choice else { break };
            let group = &mut pending[index];
            let (tasks, verified) = self.prepare_group(group).await?;
            completed &= verified;
            if !tasks.is_empty() {
                let seconds = group_seconds(&tasks);
                group.seconds = serde_json::Number::from_f64(seconds).unwrap();
                let Some(kind) = access.kind(now_ms(), seconds + self.buffer) else {
                    // 刷新任务状态期间权益可能已经到期，重新排队而不是强行启动。
                    group.tasks = tasks;
                    continue;
                };
                completed &= self
                    .execute_group(group, tasks, kind, &mut click_tasks, None)
                    .await?;
            }
            pending.remove(index);
            if matches!(access, QueueAccess::Free(_)) && !pending.is_empty() {
                let renewed = self.queue_membership().await?;
                if renewed.is_some() {
                    self.log("已确认账号有新的有效会员时长，继续执行剩余任务", "info")
                        .await?;
                }
                membership = renewed;
            }
        }
        for group in pending {
            let reason = match access_by_game[&group_game(group)] {
                FreeAccess::Limited { start, end } if (start..end).contains(&now_ms()) => {
                    "限免剩余时间不足以完成任务和结算"
                }
                _ => "无已确认有效的会员时长或免费资格",
            };
            self.log(
                format!(
                    "{} 暂未执行：{reason}",
                    group
                        .game_name
                        .value()
                        .map(String::as_str)
                        .unwrap_or("游戏")
                ),
                "warn",
            )
            .await?;
        }
        if !click_tasks.is_empty() {
            self.log(
                format!(
                    "本轮加速等待结束，尚有 {} 项点击任务未执行",
                    click_tasks.len()
                ),
                "warn",
            )
            .await?;
            return Ok(false);
        }
        Ok(completed)
    }

    pub(super) async fn prepare_group(
        &self,
        group: &TaskGroup,
    ) -> Result<(Vec<PlannedTask>, bool), String> {
        let mut pending = Vec::new();
        let mut verified = true;
        for task in &group.tasks {
            self.assert_running().await?;
            let id = &task.activity_id;
            let activity = self.refresh(id).await?;
            let fresh = activity["tasks"]
                .as_array()
                .and_then(|ts| ts.iter().find(|t| t["id"] == json!(task.task_id)));
            match fresh {
                Some(t)
                    if crate::domain::mobile_task_reason(t).is_some()
                        || crate::domain::mobile_task_reason(&json!(task)).is_some() =>
                {
                    verified = false;
                    self.log(
                        format!("跳过手机端任务：{}", t["title"].as_str().unwrap_or("")),
                        "warn",
                    )
                    .await?
                }
                Some(t) if t["status"] == 3 => self.draw_tickets(id, activity).await?,
                Some(t) if t["status"] == 2 => self.collect(task).await?,
                Some(t)
                    if t["status"] == 1
                        && (t["supported"] == true || task.manual.value() == Some(&true)) =>
                {
                    pending.push(task.clone())
                }
                _ => {
                    verified = false;
                    self.log(
                        format!(
                            "任务状态已变化：{}",
                            task.title.value().map(String::as_str).unwrap_or("")
                        ),
                        "warn",
                    )
                    .await?
                }
            }
        }
        Ok((pending, verified))
    }

    pub(super) async fn execute_group(
        &self,
        group: &TaskGroup,
        pending: Vec<PlannedTask>,
        kind: AccessKind,
        click_tasks: &mut VecDeque<PlannedTask>,
        stop_after: Option<&Notify>,
    ) -> Result<bool, String> {
        let result = self
            .accelerate(group, pending, kind, click_tasks, stop_after)
            .await;
        // 无论开始、领取还是计时失败，都仅清理本工具记录的游戏。
        self.stop_owned().await?;
        match result {
            Ok(completed) => Ok(completed),
            Err(error) => {
                if error == ACCELERATION_CHANGED
                    || self.run.lock().await.pending.is_some()
                    || self.assert_running().await.is_err()
                {
                    return Err(error);
                }
                self.log(
                    format!(
                        "{} 已跳过：{error}",
                        group
                            .game_name
                            .value()
                            .map(String::as_str)
                            .unwrap_or("游戏")
                    ),
                    "warn",
                )
                .await?;
                Ok(false)
            }
        }
    }
}
