use super::{prize_name, Engine, Mutation, RunStart};
use crate::{
    backend::{AnniversaryProgress, AnniversaryTask, WinterTaskId},
    domain::{now_ms, task_requirement, PC_PLATFORM},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::VecDeque, num::NonZeroU64};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AnniversaryOptions {
    voice: Option<String>,
    champion_game_id: Option<NonZeroU64>,
    draw: bool,
}

impl AnniversaryOptions {
    pub(super) fn parse(payload: Value) -> Result<Self, String> {
        let options: Self = serde_json::from_value(payload).map_err(|_| "周年庆选项无效")?;
        if let Some(text) = &options.voice {
            if text.trim().is_empty() || text.encode_utf16().count() > 50 {
                return Err("周年心声需填写 1 至 50 个字".into());
            }
        }
        Ok(options)
    }
}

impl AnniversaryProgress {
    fn task(&self, code: &str) -> Option<&AnniversaryTask> {
        self.page.tasks.iter().find(|task| task.task_code == code)
    }

    fn todo(&self, code: &str) -> Option<&AnniversaryTask> {
        self.task(code).filter(|task| task.status == "TODO")
    }

    fn check_dates(&self) -> Result<(), String> {
        if self.winter.status != 1
            || !(self.winter.start_time..=self.winter.end_time).contains(&now_ms())
        {
            return Err("周年庆活动未开放，请刷新活动时间".into());
        }
        Ok(())
    }
}

enum Confirmation<'a> {
    Task {
        code: &'a str,
        medal: Option<String>,
    },
    Ticket(&'a WinterTaskId),
    Draw(u64),
}

fn api(name: &str, data: Value) -> Mutation {
    Mutation::Anniversary {
        command: "anniversary_api",
        data: json!({"api":name,"data":data}),
    }
}

impl Engine {
    async fn anniversary_progress(&self) -> Result<AnniversaryProgress, String> {
        let mut service = self.service.lock().await;
        let result = service.refresh_anniversary().await;
        self.publish(service.as_ref());
        result
    }

    async fn anniversary_read(&self, command: &str, data: Value) -> Result<Value, String> {
        self.assert_running().await?;
        let mut service = self.service.lock().await;
        let result = service.anniversary_ipc(command, data).await;
        self.publish(service.as_ref());
        result.map_err(|error| error.message)
    }

    async fn submit_anniversary(
        &self,
        title: &str,
        confirmation: Confirmation<'_>,
        operation: Mutation,
    ) -> Result<AnniversaryProgress, String> {
        // 心声和报名参数只交给客户端，待核对记录只保存定位任务需要的字段。
        let mut marker =
            json!({"activityId":"anniversary","activityName":"biubiu 周年庆","taskName":title});
        marker["taskId"] = match confirmation {
            Confirmation::Task { code, .. } => json!(code),
            Confirmation::Ticket(id) => json!(id),
            Confirmation::Draw(before) => {
                marker["beforeTickets"] = json!(before);
                json!("winterSaleBuy")
            }
        };
        self.change(|run| run["message"] = json!(format!("正在执行：{title}")))
            .await?;
        let response = self.mutation(operation, marker).await?;
        if let Confirmation::Draw(before) = confirmation {
            // 先保存服务端返回的奖品；补读失败仍保留 pending，不能重抽。
            self.change(|run| {
                run["results"].as_array_mut().unwrap().push(json!({
                    "activityId":"anniversary", "activityName":"周年庆 · 冬促心愿",
                    "time":now_ms(), "prizeName":prize_name(&response), "beforeTickets":before
                }));
            })
            .await?;
        }
        let next = self.anniversary_progress().await?;
        let confirmed = match confirmation {
            Confirmation::Task { code, .. } => {
                next.task(code).is_some_and(|task| task.status == "DONE")
            }
            Confirmation::Ticket(id) => next
                .winter
                .tasks
                .iter()
                .any(|task| task.task_id.as_ref() == Some(id) && task.status == 3),
            Confirmation::Draw(before) => next.winter.lottery_ticket < before,
        };
        if !confirmed {
            return Err(format!(
                "{title} 的结果尚未确认，请在 biubiu 周年庆页面核对"
            ));
        }
        // 年度回忆正文、心声内容与报名资料均不写入记录。
        let reward = match &confirmation {
            Confirmation::Task {
                code: "growthStory",
                medal,
            } => medal.as_deref().map(|name| ("纪念勋章", name)),
            Confirmation::Task {
                code: "yearReview", ..
            } => {
                let name = response["userNameplateDTO"]["name"]
                    .as_str()
                    .filter(|s| !s.is_empty());
                Some(("年度回忆", name.unwrap_or("专属铭牌")))
            }
            Confirmation::Task {
                code: "anniversaryVoice",
                ..
            } => response["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|name| ("周年心声", name)),
            Confirmation::Draw(_) => Some(("冬促心愿", prize_name(&response))),
            _ => None,
        };
        self.change(|run| {
            if let Some((source, name)) =
                reward.filter(|_| !matches!(confirmation, Confirmation::Draw(_)))
            {
                run["results"].as_array_mut().unwrap().push(json!({
                    "activityId":"anniversary", "activityName":format!("周年庆 · {source}"),
                    "time":now_ms(), "prizeName":name
                }));
            }
            run["pending"] = Value::Null;
        })
        .await?;
        let message = match reward {
            Some((_, name)) if !name.is_empty() => format!("周年庆已完成：{title}，获得「{name}」"),
            _ => format!("周年庆已完成：{title}"),
        };
        self.log(message, "info").await?;
        Ok(next)
    }

    async fn winter_acceleration(
        &self,
        progress: &mut AnniversaryProgress,
    ) -> Result<Option<&'static str>, String> {
        let Some(task) = progress.todo("winterFreeGame") else {
            return Ok(None);
        };
        self.assert_running().await?;
        let Some(game) = progress.winter_game.as_ref() else {
            return Ok(Some("暂无可用的冬促限免 PC 游戏"));
        };
        let requirement = task_requirement(&json!({"type":7,"title":task.name}));
        if requirement["supported"] != true || requirement["platformId"] != PC_PLATFORM {
            return Ok(Some("无法识别冬促加速时长或平台"));
        }
        if self.service.lock().await.status().await?["active"] == true {
            return Ok(Some("客户端已有加速，本轮跳过冬促计时"));
        }
        let seconds = &requirement["seconds"];
        let group = json!({
            "id":"anniversary", "anniversary":true, "gameId":game.game_id,
            "gameName":game.game_name,"platformId":PC_PLATFORM,"seconds":seconds
        });
        let tasks = vec![
            json!({"key":task.task_code,"activityId":"anniversary","activityName":"biubiu 周年庆",
            "taskId":task.task_code,"title":task.name,"seconds":seconds}),
        ];
        self.change(|run| run["message"] = json!("正在累计冬促限免游戏加速时长"))
            .await?;
        let finished = self
            .execute_group(&group, tasks, "limited-free", &mut VecDeque::new())
            .await?;
        self.change(|run| run["group"] = Value::Null).await?;
        self.assert_running().await?;
        *progress = self.anniversary_progress().await?;
        if !progress
            .task("winterFreeGame")
            .is_some_and(|task| task.status == "DONE")
        {
            return Ok(Some(if finished {
                "服务器尚未确认冬促时长，请稍后刷新"
            } else {
                "冬促加速未完成，请查看执行日志"
            }));
        }
        self.log("周年庆已完成：冬促限免游戏加速", "info").await?;
        Ok(None)
    }

    async fn claim_winter_ticket(
        &self,
        progress: &mut AnniversaryProgress,
        kind: i64,
    ) -> Result<(), String> {
        let Some(task) = progress
            .winter
            .tasks
            .iter()
            .find(|task| task.kind == kind && matches!(task.status, 1 | 2))
        else {
            return Ok(());
        };
        if kind == 14
            && task.status == 1
            && !progress
                .task("winterFreeGame")
                .is_some_and(|task| task.status == "DONE")
        {
            return Ok(());
        }
        let Some(id) = &task.task_id else {
            return Ok(());
        };
        progress.check_dates()?;
        *progress = self
            .submit_anniversary(
                &task.title,
                Confirmation::Ticket(id),
                api("anniversaryV2.winterSale.task.claim", json!({"taskId":id})),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn execute_anniversary(
        &self,
        options: AnniversaryOptions,
        start: &mut Option<RunStart>,
    ) -> Result<(bool, String), String> {
        self.assert_running().await?;
        let mut progress = self.anniversary_progress().await?;
        progress.check_dates()?;
        if let Some(id) = options.champion_game_id {
            if !progress
                .champion_games
                .iter()
                .any(|game| game.game_id == id)
            {
                return Err("所选专线游戏已不可用，请重新选择".into());
            }
        }
        *start = Some(self.begin_run(Value::Null, "正在核对周年庆任务").await?);
        for code in [
            "growthStory",
            "yearReview",
            "anniversaryVoice",
            "championLine",
        ] {
            let Some(task) = progress.todo(code) else {
                continue;
            };
            let mut medal = None;
            let operation = match code {
                "growthStory" => {
                    let info = self
                        .anniversary_read(
                            "nameplate_status",
                            json!({"nameplateCode":"anniversary_2026"}),
                        )
                        .await?;
                    medal = Some(super::text(&info, "name")?.to_owned());
                    Mutation::Anniversary {
                        command: "anniversary_reveal_task_complete",
                        data: json!({}),
                    }
                }
                "yearReview" => api("yearReview.open", json!({})),
                "anniversaryVoice" => {
                    let Some(content) = &options.voice else {
                        continue;
                    };
                    api("voice.submit", json!({"content":content.trim()}))
                }
                "championLine" => {
                    let Some(id) = options.champion_game_id else {
                        continue;
                    };
                    let check = self
                        .anniversary_read(
                            "anniversary_api",
                            json!({"api":"championline.lottery.apply.check","data":{"gameId":id}}),
                        )
                        .await?;
                    if check["gameId"] != id.get() || check["applied"] != false {
                        return Err("该专线申请已提交或暂不可用，请在客户端核对".into());
                    }
                    api("championline.lottery.apply.submit", json!({"gameId":id}))
                }
                _ => unreachable!(),
            };
            progress = self
                .submit_anniversary(&task.name, Confirmation::Task { code, medal }, operation)
                .await?;
        }

        // 冬促子活动的 12 是签到，14 是当日加速。两者与普通活动任务类型独立。
        self.claim_winter_ticket(&mut progress, 12).await?;
        let skipped = self.winter_acceleration(&mut progress).await?;
        self.claim_winter_ticket(&mut progress, 14).await?;
        while options.draw && progress.winter.lottery_ticket > 0 {
            progress.check_dates()?;
            progress = self
                .submit_anniversary(
                    "冬促心愿抽奖",
                    Confirmation::Draw(progress.winter.lottery_ticket),
                    api("anniversaryV2.winterSale.draw", json!({})),
                )
                .await?;
        }
        let done = progress
            .page
            .tasks
            .iter()
            .filter(|task| task.status == "DONE")
            .count();
        let message = format!(
            "周年庆已完成 {done}/{} 项，每轮可得 {} 份掉宝。{}",
            progress.page.tasks.len(),
            progress.page.share_count,
            skipped.unwrap_or("")
        );
        Ok((skipped.is_none(), message))
    }
}
