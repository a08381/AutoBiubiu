use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) fn anniversary_data(response: &Value) -> Result<&Value, ApiError> {
    let state = response["state"]["code"].as_u64();
    if response["code"] == 200 {
        if let Some(code) = state.filter(|code| *code > 0 && *code != 2_000_000) {
            return Err(ApiError::known(format!(
                "周年庆请求被拒绝（{code}），请在客户端查看活动状态"
            )));
        }
        if state == Some(2_000_000)
            && response["isSuccess"] != false
            && response["data"]["success"] != false
        {
            return Ok(&response["data"]);
        }
    }
    Err(ApiError::unknown(
        "周年庆请求结果不明，请在客户端核对活动状态",
    ))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryProgress {
    #[serde(flatten)]
    pub(crate) page: AnniversaryPage,
    pub(crate) winter: WinterSale,
    pub(crate) winter_game: Option<WinterGame>,
    pub(crate) champion_games: Vec<ChampionGame>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryPage {
    pub(crate) tasks: Vec<AnniversaryTask>,
    pub(crate) rounds: Vec<AnniversaryRound>,
    pub(crate) share_count: u64,
    pub(crate) pending_count: u64,
    pub(crate) pool_value: u64,
    pub(crate) countdown_target_time: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryTask {
    pub(crate) task_code: String,
    pub(crate) name: String,
    pub(crate) contribution_days: u64,
    pub(crate) status: String,
    #[serde(skip_serializing)]
    pub(super) target_url: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryRound {
    pub(crate) drop_date: i64,
    pub(crate) status: String,
}

#[derive(Deserialize)]
pub(super) struct ChampionGames {
    pub(super) games: Vec<ChampionGame>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChampionGame {
    pub(crate) game_id: std::num::NonZeroU64,
    pub(crate) game_name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterGame {
    pub(crate) game_id: i64,
    pub(crate) game_name: String,
    #[serde(skip_serializing)]
    pub(crate) seconds: f64,
    #[serde(skip_serializing)]
    pub(crate) expires_at: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterSale {
    pub(crate) lottery_ticket: u64,
    pub(crate) start_time: i64,
    pub(crate) end_time: i64,
    pub(crate) status: i64,
    pub(crate) tasks: Vec<WinterTask>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterTask {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<WinterTaskId>,
    #[serde(rename = "type")]
    pub(crate) kind: i64,
    pub(crate) status: i64,
    pub(crate) title: String,
    pub(crate) sub_title: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum WinterTaskId {
    Number(serde_json::Number),
    Text(#[serde(deserialize_with = "winter_task_id_text")] String),
}

fn winter_task_id_text<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let id = String::deserialize(input)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("冬促任务编号不能为空"));
    }
    Ok(id)
}

impl Backend {
    pub(crate) async fn refresh_winter_sale(&mut self) -> Result<WinterSale, String> {
        let winter: WinterSale = self
            .anniversary_api("anniversaryV2.winterSale.page.get")
            .await?;
        if self.anniversary.is_object() {
            self.anniversary["winter"] =
                serde_json::to_value(&winter).map_err(|_| "冬促子活动数据格式无效".to_owned())?;
        }
        Ok(winter)
    }

    pub(crate) async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String> {
        self.anniversary = Value::Null;
        if self.connection["connected"] != true {
            return Err("请先连接客户端，再刷新周年庆活动".to_owned());
        }
        if !self.logged_in().await? {
            return Err("请先在 biubiu 客户端登录".to_owned());
        }
        let response = self.ipc("anniversary_drop_page_get", json!({})).await?;
        let page =
            AnniversaryPage::deserialize(anniversary_data(&response).map_err(|e| e.message)?)
                .map_err(|_| "周年庆任务或场次数据格式无效".to_owned())?;
        let champion: ChampionGames = self
            .anniversary_api("championline.lottery.game.list")
            .await?;
        let winter: WinterSale = self
            .anniversary_api("anniversaryV2.winterSale.page.get")
            .await?;
        let progress = AnniversaryProgress {
            winter_game: self.winter_game(&page.tasks).await?,
            page,
            winter,
            champion_games: champion.games,
        };
        self.anniversary = json!(progress);
        Ok(progress)
    }

    async fn anniversary_api<T: serde::de::DeserializeOwned>(
        &mut self,
        api: &str,
    ) -> Result<T, String> {
        let response = self
            .ipc("anniversary_api", json!({"api":api,"data":{}}))
            .await?;
        T::deserialize(&anniversary_data(&response).map_err(|e| e.message)?["data"])
            .map_err(|_| "周年庆子活动数据格式无效".to_owned())
    }

    pub(crate) async fn anniversary_ipc(
        &mut self,
        command: &str,
        data: Value,
    ) -> Result<Value, ApiError> {
        let response = self.ipc(command, data).await.map_err(ApiError::unknown)?;
        let data = anniversary_data(&response)?;
        Ok(data.get("data").unwrap_or(data).clone())
    }

    pub(super) async fn winter_game(
        &mut self,
        tasks: &[AnniversaryTask],
    ) -> Result<Option<WinterGame>, String> {
        let Some(task) = tasks
            .iter()
            .find(|task| task.task_code == "winterFreeGame" && task.status == "TODO")
        else {
            return Ok(None);
        };
        let requirement = domain::task_requirement(&json!({"type":7,"title":task.name}));
        if requirement["supported"] != true || requirement["platformId"] != domain::PC_PLATFORM {
            return Ok(None);
        }
        let seconds = requirement["seconds"].as_f64().unwrap();
        let Some(link) = task
            .target_url
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
        else {
            return Ok(None);
        };
        let Some(game_set_id) = link
            .query_pairs()
            .find(|(key, _)| key == "gameSetId")
            .and_then(|(_, id)| id.parse::<std::num::NonZeroU64>().ok())
        else {
            return Ok(None);
        };
        let mut seen = HashSet::new();
        let mut page = 1;
        loop {
            let response = self
                .ipc(
                    "get-game-set-by-ids",
                    json!({"gameSetId":game_set_id,"page":page}),
                )
                .await?;
            let games = response["list"].as_array().ok_or("冬促游戏列表格式无效")?;
            let before = seen.len();
            let now = domain::now_ms();
            for game in games {
                let info = &game["gameInfo"];
                let Some(game_id) = positive_integer(&info["gameId"]) else {
                    continue;
                };
                seen.insert(game_id);
                let access = FreeAccess::from_game(info, false);
                let FreeAccess::Limited { end, .. } = access else {
                    continue;
                };
                let name = game_name(game);
                if info["platformId"] == domain::PC_PLATFORM
                    && !name.is_empty()
                    && game["areaList"].get(0).is_some()
                    && game["speedupModelList"].get(0).is_some()
                    && access.kind(now, seconds + SETTLEMENT_SECONDS).is_some()
                {
                    return Ok(Some(WinterGame {
                        game_id,
                        game_name: name.to_owned(),
                        seconds,
                        expires_at: end,
                    }));
                }
            }
            if seen.len() == before {
                return Ok(None);
            }
            page += 1;
        }
    }
}
