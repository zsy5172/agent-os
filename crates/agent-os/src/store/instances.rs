//! 实例的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    pub fn create_instance(&self, new: NewInstance) -> Result<Instance> {
        self.create_instance_with(new, None)
    }

    /// 同 [`Store::create_instance`]，`after_insert` 在同一事务里执行，用于保存幂等结果（17）。
    pub fn create_instance_with(
        &self,
        new: NewInstance,
        after_insert: Option<AfterInsert<'_>>,
    ) -> Result<Instance> {
        let id = random_id("inst-");
        let workspace_id = random_id("ws-");
        let ts = now();
        let runtime = serde_json::to_string(&new.runtime)?;
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO instances (id, state, workspace_id, prompt, config_rev, name, backend,
                   model_connection, model, auto_memory, runtime_applied, runtime_pending,
                   created_at, updated_at, description, codex_account, codex_prompt, node_id)
                 VALUES (?1, 'stopped', ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?10, ?11,
                   ?12, ?13, ?14)",
                params![
                    id,
                    workspace_id,
                    new.prompt,
                    new.name,
                    new.backend,
                    new.model_connection,
                    new.model,
                    new.auto_memory,
                    runtime,
                    ts,
                    new.description,
                    new.codex_account,
                    new.codex_prompt,
                    new.node_id
                ],
            )?;
            insert_config_rev(&tx, &id, 1)?;
            insert_routes(&tx, &id, &new.routes)?;
            if let Some(f) = &after_insert {
                f(&tx, &id)?;
            }
            // 目录创建失败也必须回滚，避免已保存成功回执却没有可用的工作区。
            if new.node_id == crate::supervisor::nodes::LOCAL {
                create_private_dir(&self.workspace_path(&workspace_id))?;
            }
            tx.commit()?;
        }
        self.get_instance(&id)
    }

    pub fn get_instance(&self, id: &str) -> Result<Instance> {
        let conn = self.conn();
        load_instance(&conn, id)?.ok_or(StoreError::NotFound)
    }

    pub fn list_instances(&self, include_archived: bool) -> Result<Vec<Instance>> {
        // 两次查询：实例一次、路由一次，不按实例逐个查（扫描每 2 秒一次）。
        let conn = self.conn();
        let rows: Vec<InstanceRow> = conn
            .prepare(&format!(
                "SELECT {INSTANCE_COLS} FROM instances WHERE archived = 0 OR ?1
                 ORDER BY created_at, id"
            ))?
            .query_map([include_archived], row_to_instance)?
            .collect::<db::Result<_>>()?;
        let mut routes: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let pairs: Vec<(String, String)> = conn
            .prepare(
                "SELECT r.instance_id, r.route FROM instance_routes r
                 JOIN instances i ON i.id = r.instance_id
                 WHERE i.archived = 0 OR ?1 ORDER BY r.instance_id, r.route",
            )?
            .query_map([include_archived], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<_>>()?;
        for (id, route) in pairs {
            routes.entry(id).or_default().push(route);
        }
        rows.into_iter()
            .map(|row| {
                let r = routes.remove(&row.0.id).unwrap_or_default();
                finish_instance(row, r)
            })
            .collect()
    }

    /// 按读取时的 `config_rev` 修改配置。修订号不一致时返回冲突，不覆盖。
    pub fn update_instance(
        &self,
        id: &str,
        expected_rev: i64,
        patch: InstancePatch,
    ) -> Result<Instance> {
        self.update_instance_with(id, expected_rev, patch, None)
    }

    /// 同 [`Store::update_instance`]，`after_update` 在同一事务里以新修订号执行（17）。
    /// 没有变化时不执行。
    pub fn update_instance_with(
        &self,
        id: &str,
        expected_rev: i64,
        patch: InstancePatch,
        after_update: Option<AfterUpdate<'_>>,
    ) -> Result<Instance> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let cur = load_instance(&tx, id)?.ok_or(StoreError::NotFound)?;
            if cur.archived {
                return Err(StoreError::Conflict("instance archived".into()));
            }
            if cur.config_rev != expected_rev {
                return Err(StoreError::Conflict("config_rev".into()));
            }
            let mut next = cur.clone();
            if let Some(v) = patch.name {
                next.name = v;
            }
            if let Some(v) = patch.description {
                next.description = v;
            }
            if let Some(v) = patch.backend {
                next.backend = v;
            }
            if let Some(v) = patch.model_connection {
                next.model_connection = v;
            }
            if let Some(v) = patch.model {
                next.model = v;
            }
            if let Some(v) = patch.prompt {
                next.prompt = v;
            }
            if let Some(v) = patch.auto_memory {
                next.auto_memory = v;
            }
            if let Some(v) = patch.runtime {
                next.runtime_pending = v;
            }
            if let Some(v) = patch.codex_account {
                next.codex_account = v;
            }
            if let Some(v) = patch.codex_prompt {
                next.codex_prompt = v;
            }
            let routes_changed = match &patch.routes {
                Some(r) => {
                    let mut a = r.clone();
                    a.sort();
                    a != cur.routes
                }
                None => false,
            };
            let changed = routes_changed
                || next.name != cur.name
                || next.description != cur.description
                || next.backend != cur.backend
                || next.model_connection != cur.model_connection
                || next.model != cur.model
                || next.prompt != cur.prompt
                || next.auto_memory != cur.auto_memory
                || next.runtime_pending != cur.runtime_pending
                || next.codex_account != cur.codex_account
                || next.codex_prompt != cur.codex_prompt;
            if !changed {
                return Ok(cur);
            }
            let rev = cur.config_rev + 1;
            tx.execute(
                "UPDATE instances SET name=?2, backend=?3, model_connection=?4, model=?5,
                   prompt=?6, auto_memory=?7, runtime_pending=?8,
                   config_rev=?9, updated_at=?10, description=?11, codex_account=?12,
                   codex_prompt=?13 WHERE id=?1",
                params![
                    id,
                    next.name,
                    next.backend,
                    next.model_connection,
                    next.model,
                    next.prompt,
                    next.auto_memory,
                    serde_json::to_string(&next.runtime_pending)?,
                    rev,
                    now(),
                    next.description,
                    next.codex_account,
                    next.codex_prompt
                ],
            )?;
            insert_config_rev(&tx, id, rev)?;
            if let Some(routes) = patch.routes {
                // 即时消息绑定由消息入口页管理，实例设置里的入口列表不覆盖它们（22）。
                tx.execute(
                    &format!("DELETE FROM instance_routes WHERE instance_id=?1 AND {NOT_IM_ROUTE}"),
                    [id],
                )?;
                insert_routes(&tx, id, &routes)?;
            }
            if let Some(f) = &after_update {
                f(&tx, rev)?;
            }
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.get_instance(id)
    }

    pub fn set_state(&self, id: &str, state: &str, last_error: Option<&str>) -> Result<()> {
        let before: Option<(String, String)> = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let before = if matches!(state, "error" | "paused") {
                tx.query_row("SELECT state, name FROM instances WHERE id=?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?
            } else {
                None
            };
            tx.execute(
                "UPDATE instances SET state=?2, last_error=COALESCE(?3, last_error), updated_at=?4 WHERE id=?1",
                params![id, state, last_error, now()],
            )?;
            // 进入 error 或 paused 时推送“实例需要处理”，与改状态同一事务（admin-pwa.md）。
            if let Some((prev, _)) = &before
                && prev != state
            {
                let key = format!("attention:{id}:{}", crate::util::random_token(12));
                crate::admin::push::queue_event(&tx, &key, Some(id), "attention")?;
            }
            tx.commit()?;
            before
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        // 其他实例进入 error 或 paused 时唤醒管理 Agent（17、runtime.md 暂停）。
        if let Some((prev, name)) = before
            && prev != state
        {
            self.state_notice(id, &name, state, last_error.unwrap_or(""));
        }
        Ok(())
    }

    fn state_notice(&self, id: &str, name: &str, state: &str, why: &str) {
        self.manager_notice(
            Some(id),
            &format!("instance {name} {id} {state}: {why}"),
            true,
        );
    }

    /// 模型循环发现本代不能派发时暂停实例（runtime.md 暂停）。只从运行中的循环状态
    /// 进入，不覆盖握手暂停等其他原因。返回是否改变了状态。
    pub fn pause_loop(&self, id: &str, epoch: i64, why: &str) -> Result<bool> {
        let name: Option<String> = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE instances SET state='paused', last_error=?3, updated_at=?4
                 WHERE id=?1 AND epoch=?2 AND enabled=1 AND state IN ('waiting','thinking','executing')",
                params![id, epoch, why, now()],
            )?;
            if n == 0 {
                return Ok(false);
            }
            let name = tx
                .query_row("SELECT name FROM instances WHERE id=?1", [id], |r| r.get(0))
                .optional()?;
            let key = format!("attention:{id}:{}", crate::util::random_token(12));
            crate::admin::push::queue_event(&tx, &key, Some(id), "attention")?;
            tx.commit()?;
            name
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.state_notice(id, name.as_deref().unwrap_or(""), "paused", why);
        Ok(true)
    }

    /// 暂停的原因消失：改回 `waiting` 并清除最近错误，写一条不唤醒的系统事件。
    /// `epoch` 给出时只恢复这一代。返回是否改变了状态。
    pub fn resume_paused(&self, id: &str, epoch: Option<i64>) -> Result<bool> {
        let name: Option<String> = {
            let conn = self.conn();
            let n = conn.execute(
                "UPDATE instances SET state='waiting', last_error=NULL, updated_at=?3
                 WHERE id=?1 AND state='paused' AND enabled=1 AND (?2 < 0 OR epoch=?2)",
                params![id, epoch.unwrap_or(-1), now()],
            )?;
            if n == 0 {
                return Ok(false);
            }
            conn.query_row("SELECT name FROM instances WHERE id=?1", [id], |r| r.get(0))
                .optional()?
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.manager_notice(
            Some(id),
            &format!("instance {} {id} resumed", name.unwrap_or_default()),
            false,
        );
        Ok(true)
    }

    pub fn clear_error(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE instances SET last_error=NULL WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET enabled=?2, updated_at=?3 WHERE id=?1",
            params![id, enabled, now()],
        )?;
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }

    /// 分配新一代：递增代次，生成沙箱 ID，状态置为 `starting`。
    pub fn begin_boot(&self, id: &str) -> Result<(i64, String)> {
        self.begin_boot_after(id, 0)
    }

    /// 同 [`Self::begin_boot`]，新代次还要大于 `floor`：所属节点报告过更高的代次时不复用（18）。
    pub fn begin_boot_after(&self, id: &str, floor: i64) -> Result<(i64, String)> {
        let out = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let epoch: i64 =
                tx.query_row("SELECT epoch FROM instances WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            let epoch = epoch.max(floor) + 1;
            let runtime_id = format!("aos-{id}-e{epoch}");
            tx.execute(
                "UPDATE instances SET epoch=?2, runtime_id=?3, state='starting', updated_at=?4 WHERE id=?1",
                params![id, epoch, runtime_id, now()],
            )?;
            tx.commit()?;
            (epoch, runtime_id)
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(out)
    }

    /// 现场有比记录新的沙箱而管理员要停掉它时，把记录改为那一代（18）。代次只增不减。
    pub fn record_newer(&self, id: &str, epoch: i64, runtime_id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET epoch=?2, runtime_id=?3, updated_at=?4 WHERE id=?1 AND epoch<?2",
            params![id, epoch, runtime_id, now()],
        )?;
        Ok(())
    }

    /// 最近一次就绪的代次。从未就绪时为空。
    pub fn booted_epoch(&self, id: &str) -> Result<Option<i64>> {
        Ok(self.conn().query_row(
            "SELECT MAX(CAST(external_id AS BIGINT)) FROM events
             WHERE instance_id=?1 AND source='system.booted'",
            [id],
            |r| r.get(0),
        )?)
    }

    /// 沿用已分配的目标代次再启动（重建中断后继续，14）。代次已经变了时返回冲突。
    pub fn begin_boot_at(&self, id: &str, epoch: i64) -> Result<(i64, String)> {
        let runtime_id = format!("aos-{id}-e{epoch}");
        let n = self.conn().execute(
            "UPDATE instances SET runtime_id=?3, state='starting', updated_at=?4
             WHERE id=?1 AND epoch=?2",
            params![id, epoch, runtime_id, now()],
        )?;
        if n != 1 {
            return Err(StoreError::Conflict(format!(
                "实例 {id} 的代次已不是 {epoch}"
            )));
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok((epoch, runtime_id))
    }

    /// 新一代就绪：同一事务写入就绪状态与 `system.booted` 事件，见 04 与 14。
    pub fn finish_boot(&self, id: &str, epoch: i64, boot: Value) -> Result<i64> {
        let ts = now();
        let mut recovered = None;
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE instances SET state='waiting', enabled=1, started_at=?2, last_error=NULL,
                   last_activity_at=?2, updated_at=?2 WHERE id=?1",
                params![id, ts],
            )?;
            let mut payload = boot;
            payload["kind"] = json!("booted");
            payload["epoch"] = json!(epoch);
            let body = serde_json::to_string(&payload)?;
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.booted', ?2, ?3, NULL, ?4, 1) ON CONFLICT DO NOTHING",
                params![id, epoch.to_string(), body, ts],
            )?;
            let seq = if inserted == 1 {
                let reason = payload["reason"].as_str().unwrap_or("");
                if matches!(reason, "init_crash" | "host_reboot") {
                    recovered = Some(reason.to_string());
                }
                insert_timeline(&tx, id, "system", &ts, &payload)?
            } else {
                tx.query_row(
                    "SELECT seq FROM timeline WHERE instance_id=?1 AND type='system'
                       AND json_extract(payload,'$.kind')='booted' AND json_extract(payload,'$.epoch')=?2",
                    params![id, epoch],
                    |r| r.get(0),
                )?
            };
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: id.into(),
            seq,
        });
        self.notify(Notice::State {
            instance: id.into(),
        });
        // 自动恢复随下一批事件交付给管理 Agent（17）。
        if let Some(reason) = recovered
            && let Ok(i) = self.get_instance(id)
        {
            self.manager_notice(
                Some(id),
                &format!("instance {} {id} recovered: {reason}", i.name),
                false,
            );
        }
        Ok(seq)
    }

    /// 递增决策代号，使迟到的生成结果失效。
    pub fn bump_decision(&self, id: &str) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "UPDATE instances SET decision = decision + 1 WHERE id=?1",
            [id],
        )?;
        Ok(
            conn.query_row("SELECT decision FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?,
        )
    }

    /// 重建系统时采用待应用的运行设置。
    pub fn apply_pending_runtime(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET runtime_applied = runtime_pending, updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    pub fn archive_instance(&self, id: &str) -> Result<()> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            // 即时消息绑定在归档时解除，不随恢复归档还原（22）。
            let routes: Vec<String> = tx
                .prepare(&format!(
                    "SELECT route FROM instance_routes WHERE instance_id=?1 AND {NOT_IM_ROUTE}
                     ORDER BY route"
                ))?
                .query_map([id], |r| r.get(0))?
                .collect::<db::Result<_>>()?;
            tx.execute(
                "DELETE FROM im_operators WHERE route IN
                   (SELECT route FROM instance_routes WHERE instance_id=?1)",
                [id],
            )?;
            tx.execute(
                "UPDATE im_chats SET state='unbound' WHERE entry || ':' || chat_key IN
                   (SELECT route FROM instance_routes WHERE instance_id=?1)",
                [id],
            )?;
            tx.execute("DELETE FROM instance_routes WHERE instance_id=?1", [id])?;
            // 硬件授权随归档收回（24）。
            tx.execute("DELETE FROM hardware_grants WHERE instance_id=?1", [id])?;
            tx.execute("DELETE FROM instance_ports WHERE instance_id=?1", [id])?;
            tx.execute(
                "UPDATE instances SET archived=1, enabled=0, state='stopped', archived_at=?2,
                   updated_at=?2, can_manage=0, archived_routes=?3 WHERE id=?1",
                params![id, now(), serde_json::to_string(&routes)?],
            )?;
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }

    pub fn touch_activity(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET last_activity_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// 最近一次启动通知。
    pub fn last_boot(&self, id: &str) -> Result<Option<TimelineRow>> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT seq, instance_id, type, at, payload FROM timeline WHERE instance_id=?1
                   AND type='system' AND json_extract(payload,'$.kind')='booted'
                 ORDER BY seq DESC LIMIT 1",
                [id],
                row_to_timeline,
            )
            .optional()?)
    }
}
