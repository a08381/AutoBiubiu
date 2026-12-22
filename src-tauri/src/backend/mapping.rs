use super::*;

impl Backend {
    pub async fn search(&mut self, keyword: &str, platform: i64) -> Result<Vec<Value>, String> {
        Ok(self
            .search_raw(keyword, platform)
            .await?
            .iter()
            .map(ui_game)
            .collect())
    }

    pub async fn set_mapping(&mut self, payload: &Value) -> Result<(), String> {
        let key = payload["key"].as_str().ok_or("任务编号无效")?;
        let game_id = positive_integer(&payload["gameId"]).ok_or("游戏编号或时间无效")?;
        let seconds = payload["seconds"]
            .as_f64()
            .filter(|n| n.is_finite() && (1.0..=86400.0).contains(n))
            .ok_or("游戏编号或时间无效")?;
        let area_id = optional_area(&payload["areaId"])?;
        let (activity_index, task_index) = self.task_position(key).ok_or("任务不存在，请刷新")?;
        let task = self.activities[activity_index]["tasks"][task_index].clone();
        validate_manual_task(&task, seconds)?;
        let platform = domain::task_platform(&task)?;
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        let area = if let Some(id) = area_id {
            Some(
                game["areaList"]
                    .as_array()
                    .and_then(|areas| {
                        areas
                            .iter()
                            .find(|area| positive_integer(&area["areaId"]) == Some(id))
                    })
                    .ok_or("区服编号无效")?
                    .clone(),
            )
        } else {
            None
        };
        let mapping = GameMapping {
            game_id: RecordField::Value(game_id.into()),
            game_name: RecordField::Value(game_name(&game).to_owned()),
            platform_id: RecordField::Value(platform.into()),
            area_id: area
                .as_ref()
                .and_then(|area| positive_integer(&area["areaId"]))
                .map_or(RecordField::Missing, |id| RecordField::Value(id.into())),
            area_name: area
                .as_ref()
                .and_then(|area| area["name"].as_str())
                .map_or(RecordField::Missing, |name| {
                    RecordField::Value(name.to_owned())
                }),
            seconds: RecordField::Value(serde_json::Number::from_f64(seconds).unwrap()),
            manual: RecordField::Value(true),
            extra: Default::default(),
        };
        let mut mappings = self.mappings.clone();
        mappings.insert(key.to_owned(), MappingRecord::Typed(mapping));
        let mut activities = self.activities.clone();
        activities[activity_index]["tasks"][task_index]["supported"] = json!(true);
        activities[activity_index]["tasks"][task_index]["reason"] = json!("");
        self.storage
            .write("mappings.json", &json!(&mappings))
            .await?;
        self.mappings = mappings;
        let entries = self.entries.clone();
        let updated_at = self.updated_at.clone();
        self.save_catalog(&entries, &activities, &updated_at)
            .await?;
        self.activities = activities;
        Ok(())
    }

    async fn search_raw(&mut self, keyword: &str, platform: i64) -> Result<Vec<Value>, String> {
        if keyword.trim().is_empty() || keyword.encode_utf16().count() > 80 {
            return Err("搜索词无效".to_owned());
        }
        if !domain::supported_platform(platform) {
            return Err("游戏搜索平台无效".to_owned());
        }
        let result = self.ipc("search-game-list-combine", json!({"keyword":keyword,"searchPlatformIds":[platform],"page":{"page":1,"size":30},"isLimitedFree":false})).await?;
        if result["success"] != true {
            return Err(format!("游戏搜索失败：{keyword}"));
        }
        let list = result["list"].as_array().ok_or("游戏搜索列表格式无效")?;
        let candidates = list
            .iter()
            .filter(|game| {
                game["gameInfo"]["platformId"].as_i64() == Some(platform)
                    && positive_integer(&game["gameInfo"]["gameId"]).is_some()
            })
            .cloned()
            .collect::<Vec<_>>();
        if candidates.is_empty() && !list.is_empty() {
            let raw_candidates = Value::Array(
                list.iter()
                    .map(|candidate| {
                        let game = &candidate["gameInfo"];
                        json!({
                            "gameId":game["gameId"],
                            "platformId":game["platformId"],
                            "aliasName":game["aliasName"],
                            "gameName":game["gameName"],
                            "originName":game["originName"],
                            "aliasSearchName":game["aliasSearchName"]
                        })
                    })
                    .collect(),
            );
            let _ = self
                .storage
                .log(&json!({
                    "time":domain::now_ms(),
                    "level":"debug",
                    "message":format!(
                        "游戏搜索原始响应全部被过滤：keyword={keyword:?} requestedPlatform={platform} rawCandidates={raw_candidates}"
                    )
                }))
                .await;
        }
        Ok(candidates)
    }

    pub(crate) async fn free_catalog(&mut self) -> Result<HashSet<i64>, String> {
        let response = self.ipc("get-free-game-library", json!({})).await?;
        free_catalog_ids(&response)
    }

    pub(crate) async fn free_access(
        &mut self,
        game_id: i64,
        platform: i64,
        in_free_catalog: bool,
    ) -> Result<FreeAccess, String> {
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        Ok(FreeAccess::from_game(&game["gameInfo"], in_free_catalog))
    }

    pub(super) async fn game(&mut self, game_id: i64) -> Result<Value, String> {
        let games = self.ipc("get-games-by-ids", json!([game_id])).await?;
        games
            .as_array()
            .and_then(|games| {
                games
                    .iter()
                    .find(|g| positive_integer(&g["gameInfo"]["gameId"]) == Some(game_id))
            })
            .cloned()
            .ok_or_else(|| format!("游戏已下架或不可用：{game_id}"))
    }

    pub(super) async fn resolve_games(&mut self) -> Result<(), String> {
        let mut cache: HashMap<(String, i64), Vec<Value>> = HashMap::new();
        let mut mappings = self.mappings.clone();
        discard_mobile_mappings(&mut mappings, &self.activities);
        for activity in self.activities.clone() {
            for task in activity["tasks"].as_array().into_iter().flatten() {
                if domain::mobile_task_reason(task).is_some() {
                    continue;
                }
                let key = format!(
                    "{}:{}",
                    domain::value_id(&activity["id"]),
                    domain::value_id(&task["id"])
                );
                let platform = match domain::task_platform(task) {
                    Ok(platform) => platform,
                    Err(_) => continue,
                };
                discard_mismatched_mapping(&mut mappings, &key, platform);
                if task["supported"] != true
                    || mappings.get(&key).is_some_and(MappingRecord::is_manual)
                {
                    continue;
                }
                let query = match domain::normalize_name(text(&task["gameName"])).as_str() {
                    "apex" => "Apex英雄",
                    "pubg" => "绝地求生",
                    "cod" => "使命召唤系列",
                    _ => text(&task["gameName"]),
                }
                .to_owned();
                if query.is_empty() {
                    continue;
                }
                let mut matched_game = None;
                let mut search_diagnostics = Vec::new();
                for search_term in domain::game_search_terms(&query) {
                    let cache_key = (search_term.clone(), platform);
                    if !cache.contains_key(&cache_key) {
                        // 同名主机条目不能复用 PC 或另一主机平台的搜索结果。
                        match self.search_raw(&search_term, platform).await {
                            Ok(games) => {
                                cache.insert(cache_key.clone(), games);
                            }
                            Err(error) => {
                                search_diagnostics
                                    .push(format!("keyword={search_term:?} searchError={error:?}"));
                                cache.insert(cache_key.clone(), Vec::new());
                            }
                        }
                    }
                    let candidates = &cache[&cache_key];
                    search_diagnostics.push(format!(
                        "keyword={search_term:?} candidates={}",
                        Value::Array(
                            candidates
                                .iter()
                                .map(|candidate| {
                                    let game = &candidate["gameInfo"];
                                    json!({
                                        "gameId":game["gameId"],
                                        "platformId":game["platformId"],
                                        "aliasName":game["aliasName"],
                                        "gameName":game["gameName"],
                                        "originName":game["originName"],
                                        "aliasSearchName":game["aliasSearchName"]
                                    })
                                })
                                .collect()
                        )
                    ));
                    matched_game = domain::choose_game(&query, candidates);
                    if matched_game.is_some() {
                        break;
                    }
                }
                let Some(game) = matched_game else {
                    let _ = self
                        .storage
                        .log(&json!({
                            "time":domain::now_ms(),
                            "level":"debug",
                            "message":format!(
                                "游戏自动匹配未命中：activityId={} taskId={} gameName={query:?} platformId={platform}; {}",
                                domain::value_id(&activity["id"]),
                                domain::value_id(&task["id"]),
                                search_diagnostics.join("; ")
                            )
                        }))
                        .await;
                    continue;
                };
                let traditional = text(&task["title"]).contains("繁中");
                let area = if traditional {
                    game["areaList"]
                        .as_array()
                        .and_then(|areas| areas.iter().find(|a| text(&a["name"]).contains("繁中")))
                } else {
                    None
                };
                if traditional && area.is_none() {
                    continue;
                }
                let mut mapping = json!({"gameId":game["gameInfo"]["gameId"],"gameName":game_name(&game),"manual":false,"platformId":platform});
                if let Some(area) = area {
                    mapping["areaId"] = area["areaId"].clone();
                    mapping["areaName"] = area["name"].clone();
                }
                mappings.insert(key, MappingRecord::from_value(mapping));
            }
        }
        self.storage
            .write("mappings.json", &json!(&mappings))
            .await?;
        self.mappings = mappings;
        Ok(())
    }
}
