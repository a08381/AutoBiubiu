use super::*;

impl Backend {
    pub async fn scan(&mut self, public_only: bool) -> Result<Value, String> {
        let entries = if public_only {
            self.entries.clone()
        } else {
            let center = self.ipc("get_active_center_info", json!({})).await?;
            let entries = center_entries(&center, &self.entries)?;
            if let Some(first) = entries.first() {
                self.obtain_session(&first.active_link).await?;
            }
            entries
        };
        if entries.is_empty() {
            return Err("首次使用请连接客户端读取活动列表，也可导入官方活动链接".to_owned());
        }
        let mut next = Vec::with_capacity(entries.len());
        for entry in &entries {
            let result = if public_only {
                self.public_info(entry).await
            } else {
                self.private_info(entry).await
            };
            match result {
                Ok(activity) => next.push(activity),
                Err(error) => {
                    let id = entry_id(entry)?;
                    next.push(json!({"id":id,"name":entry.active_name,"url":domain::public_url(&id),"tasks":[],"error":error}));
                }
            }
        }
        let updated_at = json!(domain::now_ms());
        self.save_catalog(&entries, &next, &updated_at).await?;
        self.entries = entries;
        self.activities = next;
        self.updated_at = updated_at;
        if public_only {
            self.authenticated = false;
        } else {
            self.resolve_games().await?;
        }
        Ok(json!(self.activities))
    }

    pub async fn add_url(&mut self, url: &str) -> Result<(), String> {
        let link = domain::public_url(&domain::activity_id(url)?);
        let mut entries = self.entries.clone();
        let mut activities = self.activities.clone();
        if let Some(entry) = entries.iter_mut().find(|entry| entry.active_link == link) {
            if entry.manual.value().copied().unwrap_or(false) {
                return Ok(());
            }
            entry.manual = RecordField::Value(true);
        } else {
            let mut entry = ActivityEntry {
                active_link: link,
                active_name: String::new(),
                manual: RecordField::Value(true),
                active_cover_img: RecordField::Missing,
                start_time: RecordField::Missing,
                end_time: RecordField::Missing,
                extra: Default::default(),
            };
            let activity = self.public_info(&entry).await?;
            entry.active_name = activity["name"].as_str().unwrap_or_default().to_owned();
            entries.push(entry);
            activities.push(activity);
        }
        let updated_at = self.updated_at.clone();
        self.save_catalog(&entries, &activities, &updated_at)
            .await?;
        self.entries = entries;
        self.activities = activities;
        Ok(())
    }
}
