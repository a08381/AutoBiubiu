use super::*;

impl Backend {
    pub async fn status(&mut self) -> Result<Value, String> {
        let raw = self.evaluate_client(STATUS_QUERY).await?;
        normalize_status(&raw)
    }

    pub async fn start_game(
        &mut self,
        game_id: i64,
        area_id: Option<i64>,
        platform: i64,
    ) -> Result<(Value, Arc<dyn AccelerationMonitor>), String> {
        if !domain::supported_platform(platform) {
            return Err("任务平台无效".to_owned());
        }
        if game_id <= 0 || area_id.is_some_and(|id| id <= 0) {
            return Err("游戏或区服编号无效".to_owned());
        }
        let current = self.status().await?;
        if current["active"] == true {
            if domain::acceleration_matches(&current, game_id, platform, area_id)
                && self.owned_game_id == Some(game_id)
            {
                return Ok((current, self.cdp.as_ref().unwrap().clone()));
            }
            return Err(format!(
                "正在加速 {}，请先停止当前加速",
                text(&current["gameName"])
            ));
        }
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        let local = self
            .ipc("get-local-game-config", json!({"gameId":game_id}))
            .await?;
        let payload = start_payload(&game, &local, area_id)?;
        let selected_area = positive_integer(&payload["gameAreaDto"]["area"]["areaId"]);
        // Avoid claiming a different acceleration started while metadata was loading.
        let current = self.status().await?;
        if current["active"] == true {
            return Err(format!(
                "正在加速 {}，请先停止当前加速",
                text(&current["gameName"])
            ));
        }
        self.owned_game_id = Some(game_id);
        let result = self.ipc("start-accelerate", payload).await?;
        if result == false {
            let status = self.status().await?;
            return Err(format!(
                "客户端未允许加速（{}）",
                status
                    .get("blockType")
                    .filter(|v| !v.is_null())
                    .or_else(|| status.get("code").filter(|v| !v.is_null()))
                    .map(domain::value_id)
                    .unwrap_or_else(|| "请查看客户端提示".to_owned())
            ));
        }
        let status = timeout(Duration::from_secs(50), async {
            for _ in 0..45 {
                sleep(Duration::from_secs(1)).await;
                let status = self.status().await?;
                if domain::acceleration_matches(&status, game_id, platform, selected_area) {
                    return Ok(status);
                }
                if status["code"].as_i64().is_some_and(|code| code != 0) {
                    return Err(format!(
                        "加速失败：{}",
                        if text(&status["message"]).is_empty() {
                            domain::value_id(&status["code"])
                        } else {
                            text(&status["message"]).to_owned()
                        }
                    ));
                }
            }
            Err("等待加速成功超时，请在客户端检查状态".to_owned())
        })
        .await
        .map_err(|_| "等待加速成功超时，请在客户端检查状态".to_owned())??;
        Ok((status, self.cdp.as_ref().unwrap().clone()))
    }

    pub async fn stop_game(&mut self, game_id: i64) -> Result<(), String> {
        if game_id <= 0 {
            return Err("游戏编号无效".to_owned());
        }
        // 启动时恢复旧记录。本轮引擎提前写入的启动意图不能证明客户端已收到启动请求。
        if self.owned_game_id != Some(game_id) {
            return Ok(());
        }
        let current = self.status().await?;
        if current["active"] != true || current["gameId"].as_i64() != Some(game_id) {
            self.owned_game_id = None;
            return Ok(());
        }
        // Check the ID and stop in the same renderer promise, narrowing the race
        // with a user manually switching games between separate CDP round trips.
        let expression = format!("(async()=>{{const s=await window.ipc.send({{command:'get-accelerate-data',data:{{}}}});if(s?.code===0&&s.gameId==={game_id}){{await window.ipc.send({{command:'stop-accelerate',data:{{}}}});return true;}}return false;}})()");
        self.evaluate_client(&expression).await?;
        let result = timeout(Duration::from_secs(12), async {
            for _ in 0..20 {
                let status = self.status().await?;
                if status["active"] != true || status["gameId"].as_i64() != Some(game_id) {
                    return Ok(());
                }
                sleep(Duration::from_millis(500)).await;
            }
            Err("停止加速后状态未确认".to_owned())
        })
        .await
        .map_err(|_| "停止加速后状态未确认".to_owned())?;
        if result.is_ok() {
            self.owned_game_id = None;
        }
        result
    }

    pub async fn open_activity(&mut self, id: &str) -> Result<(), String> {
        self.entry(id)?;
        self.open_url(&domain::public_url(id), "AutoBiubiu 活动")
            .await
    }

    pub async fn claim(&mut self, id: &str, task_id: &Value) -> Result<Value, ApiError> {
        self.entry(id).map_err(ApiError::known)?;
        if !(task_id.is_number() || task_id.as_str().is_some_and(|s| !s.is_empty())) {
            return Err(ApiError::known("任务编号无效"));
        }
        let task = self
            .activities
            .iter()
            .find(|activity| activity["id"] == id)
            .and_then(|activity| activity["tasks"].as_array())
            .and_then(|tasks| tasks.iter().find(|task| task["id"] == *task_id))
            .ok_or_else(|| ApiError::known("任务不存在，请刷新活动"))?;
        if let Some(reason) = domain::mobile_task_reason(task) {
            return Err(ApiError::known(reason));
        }
        self.request(
            "/reportTaskFinish",
            json!({"activityUuid":id,"taskId":task_id}),
        )
        .await
    }

    pub async fn draw(&mut self, id: &str) -> Result<Value, ApiError> {
        self.entry(id).map_err(ApiError::known)?;
        self.request("/draw", json!({"activityUuid":id})).await
    }

    pub async fn prize(&mut self, id: &str, inventory: &Value) -> Result<Value, String> {
        self.entry(id)?;
        if !(inventory.is_number() || inventory.as_str().is_some_and(|s| !s.is_empty())) {
            return Err("奖品记录编号无效".to_owned());
        }
        self.request(
            "/getActiveAwardDetail",
            json!({"activityUuid":id,"inventoryDetailId":inventory}),
        )
        .await
        .map_err(|error| error.message)
    }
}
