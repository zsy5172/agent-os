//! 节点子网和实例固定地址（20，nodes.md 第 4 批）。

use std::collections::HashSet;
use std::net::IpAddr;

use ipnet::IpNet;

use crate::db::{Conn, OptionalExtension, params};
use crate::store::{Instance, Result, Store, StoreError};
use crate::util::now;

/// 子网里可分给实例的地址：去掉网络地址、网关（第一个可用地址）和广播地址。
pub fn usable(subnet: &IpNet) -> impl Iterator<Item = IpAddr> + '_ {
    let gw = crate::supervisor::network::gateway(subnet);
    subnet.hosts().filter(move |a| Some(*a) != gw)
}

/// 地址池里的候选 /24，排除与 `taken` 重叠的网段，按顺序。
pub fn subnet_candidates(pool: &IpNet, taken: &[IpNet]) -> Vec<IpNet> {
    let IpNet::V4(p) = pool else {
        return Vec::new();
    };
    let Ok(subs) = p.subnets(24) else {
        return Vec::new();
    };
    subs.map(IpNet::V4)
        .filter(|c| !taken.iter().any(|t| overlaps(c, t)))
        .collect()
}

pub fn overlaps(a: &IpNet, b: &IpNet) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

/// 选地址：先取从未用过的，再取回收最早的。`released` 已按回收时间排序。
pub fn pick(subnet: &IpNet, taken: &HashSet<String>, released: &[String]) -> Option<String> {
    let rel: HashSet<&str> = released.iter().map(String::as_str).collect();
    let fresh = usable(subnet)
        .map(|a| a.to_string())
        .find(|a| !taken.contains(a) && !rel.contains(a.as_str()));
    fresh.or_else(|| {
        released
            .iter()
            .find(|a| {
                !taken.contains(*a)
                    && a.parse::<IpAddr>()
                        .is_ok_and(|ip| usable(subnet).any(|u| u == ip))
            })
            .cloned()
    })
}

impl Store {
    /// 节点已确认的子网。
    pub fn node_subnet(&self, node: &str) -> Result<Option<IpNet>> {
        let v: Option<Option<String>> = self
            .conn()
            .query_row("SELECT subnet FROM nodes WHERE id=?1", [node], |r| r.get(0))
            .optional()?;
        Ok(v.flatten().and_then(|s| s.parse().ok()))
    }

    /// 受管子网表：未撤销、未退出、已确认子网的节点（20，第 5 批）。
    pub fn managed_subnets(&self, include_local: bool) -> Result<Vec<crate::relay::Managed>> {
        let rows: Vec<(String, String)> = self
            .conn()
            .prepare(
                "SELECT id, subnet FROM nodes WHERE subnet IS NOT NULL AND status='active' ORDER BY id",
            )?
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<crate::db::Result<_>>()?;
        let mut v: Vec<crate::relay::Managed> = rows
            .into_iter()
            .filter(|(id, _)| include_local || id != crate::supervisor::nodes::LOCAL)
            .filter_map(|(node, s)| {
                s.parse()
                    .ok()
                    .map(|subnet| crate::relay::Managed { node, subnet })
            })
            .collect();
        v.sort_by_key(|m| m.subnet);
        Ok(v)
    }

    /// 固定地址属于哪个实例。
    pub fn instance_by_address(&self, address: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id FROM instances WHERE address=?1",
                [address],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// 所有已确认的子网（节点 ID，子网）。
    pub fn node_subnets(&self) -> Result<Vec<(String, IpNet)>> {
        Self::read_subnets(&self.conn())
    }

    fn read_subnets(conn: &Conn) -> Result<Vec<(String, IpNet)>> {
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT id, subnet FROM nodes WHERE subnet IS NOT NULL ORDER BY id")?
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<crate::db::Result<_>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, s)| s.parse().ok().map(|n| (id, n)))
            .collect())
    }

    /// 记下节点的子网。`replace` 为假时只在节点还没有子网时写入。
    /// 与其他节点的子网重叠或相同时返回冲突。
    pub fn set_node_subnet(&self, node: &str, subnet: &IpNet, replace: bool) -> Result<bool> {
        // 同一把连接锁覆盖重叠检查和写入。唯一约束只能发现完全相同的网段。
        let conn = self.conn();
        for (id, s) in Self::read_subnets(&conn)? {
            if id != node && overlaps(&s, subnet) {
                return Err(StoreError::Conflict(format!(
                    "网段 {subnet} 与节点 {id} 的 {s} 重叠"
                )));
            }
        }
        let sql = if replace {
            "UPDATE nodes SET subnet=?2, updated_at=?3 WHERE id=?1"
        } else {
            "UPDATE nodes SET subnet=?2, updated_at=?3 WHERE id=?1 AND subnet IS NULL"
        };
        match conn.execute(sql, params![node, subnet.to_string(), now()]) {
            Ok(n) => Ok(n == 1),
            Err(e) if e.is_unique_violation() => Err(StoreError::Conflict(format!(
                "网段 {subnet} 已分配给其他节点"
            ))),
            Err(e) => Err(e.into()),
        }
    }

    /// 节点报告冲突的候选子网。
    pub fn rejected_subnets(&self, node: &str) -> Result<Vec<IpNet>> {
        let v: Option<String> = self
            .conn()
            .query_row(
                "SELECT subnet_rejected FROM nodes WHERE id=?1",
                [node],
                |r| r.get(0),
            )
            .optional()?;
        let list: Vec<String> = v
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(list.iter().filter_map(|s| s.parse().ok()).collect())
    }

    pub fn reject_subnet(&self, node: &str, subnet: &IpNet) -> Result<()> {
        let mut list = self.rejected_subnets(node)?;
        if !list.contains(subnet) {
            list.push(*subnet);
        }
        let text: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        self.conn().execute(
            "UPDATE nodes SET subnet_rejected=?2 WHERE id=?1",
            params![node, serde_json::to_string(&text).expect("json")],
        )?;
        Ok(())
    }

    /// 给节点挑下一个候选子网：排除其他节点的子网和它报告过冲突的候选。
    pub fn next_subnet(&self, node: &str, pool: &IpNet) -> Result<Option<IpNet>> {
        let mut taken: Vec<IpNet> = self
            .node_subnets()?
            .into_iter()
            .filter(|(id, _)| id != node)
            .map(|(_, s)| s)
            .collect();
        taken.extend(self.rejected_subnets(node)?);
        Ok(subnet_candidates(pool, &taken).into_iter().next())
    }

    /// 实例的固定地址：已有就返回，没有就在 `subnet` 里分配（20）。
    pub fn ensure_address(&self, inst: &Instance, subnet: &IpNet) -> Result<String> {
        // 回收和分配要么一起提交，要么一起回滚。并发为同一实例取地址时也只回收一个。
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT address FROM instances WHERE id=?1",
                [&inst.id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        if let Some(address) = existing {
            tx.commit()?;
            return Ok(address);
        }
        let taken: HashSet<String> = tx
            .prepare("SELECT address FROM instances WHERE address IS NOT NULL")?
            .query_map((), |r| r.get(0))?
            .collect::<crate::db::Result<_>>()?;
        let released: Vec<String> = tx
            .prepare("SELECT address FROM used_addresses ORDER BY released_at, address")?
            .query_map((), |r| r.get(0))?
            .collect::<crate::db::Result<_>>()?;
        let addr = match pick(subnet, &taken, &released) {
            Some(a) => a,
            None => Self::reclaim(&tx, subnet)?.ok_or_else(|| {
                StoreError::Conflict(format!(
                    "address_exhausted：网段 {subnet} 的地址已用尽，没有可回收的归档实例"
                ))
            })?,
        };
        let updated = tx.execute(
            "UPDATE instances SET address=?2 WHERE id=?1 AND address IS NULL",
            params![inst.id, addr],
        )?;
        if updated != 1 {
            return Err(StoreError::Conflict("实例的地址已变更".into()));
        }
        tx.execute("DELETE FROM used_addresses WHERE address=?1", [&addr])?;
        tx.commit()?;
        Ok(addr)
    }

    /// 回收归档最早的实例的地址（网段用尽时），由调用方在同一事务中直接转给新实例。
    fn reclaim(tx: &Conn, subnet: &IpNet) -> Result<Option<String>> {
        let rows: Vec<(String, String)> = tx
            .prepare(
                "SELECT id, address FROM instances
                 WHERE archived=1 AND address IS NOT NULL
                 ORDER BY archived_at, id",
            )?
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<crate::db::Result<_>>()?;
        for (id, a) in rows {
            if !a.parse::<IpAddr>().is_ok_and(|ip| subnet.contains(&ip)) {
                continue;
            }
            let n = tx.execute(
                "UPDATE instances SET address=NULL WHERE id=?1 AND address=?2 AND archived=1",
                params![id, a],
            )?;
            if n == 1 {
                return Ok(Some(a));
            }
        }
        Ok(None)
    }

    /// 升级后：本机实例最近一次开机记录里的地址在本机子网内且没有被占用时，作为固定地址。
    pub fn adopt_legacy_addresses(&self, subnet: &IpNet) -> Result<usize> {
        let mut n = 0;
        for inst in self.list_instances(true)? {
            if inst.node_id != crate::supervisor::nodes::LOCAL || inst.address.is_some() {
                continue;
            }
            let Some(row) = self.last_boot(&inst.id)? else {
                continue;
            };
            let Some(a) = row.payload["lan_address"].as_str() else {
                continue;
            };
            let Ok(ip) = a.parse::<IpAddr>() else {
                continue;
            };
            if !usable(subnet).any(|u| u == ip) {
                continue;
            }
            match self.conn().execute(
                "UPDATE instances SET address=?2 WHERE id=?1 AND address IS NULL",
                params![inst.id, a],
            ) {
                Ok(1) => n += 1,
                Ok(_) => {}
                Err(e) if e.is_unique_violation() => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Network, NewInstance, RuntimeSettings};

    fn new_inst(store: &Store, node: &str) -> Instance {
        store
            .create_instance(NewInstance {
                name: "示例".into(),
                description: String::new(),
                backend: "native".into(),
                model_connection: "fake".into(),
                model: "fake-model".into(),
                prompt: String::new(),
                auto_memory: false,
                routes: vec![],
                runtime: RuntimeSettings {
                    base_system: "debian-13".into(),
                    cpu: 1.0,
                    memory_mb: 512,
                    pids: 256,
                    network: Network::Lan,
                    isolation: Default::default(),
                },
                codex_account: None,
                codex_prompt: String::new(),
                node_id: node.into(),
            })
            .unwrap()
    }

    fn add_node(store: &Store, id: &str) {
        store
            .conn()
            .execute(
                "INSERT INTO nodes (id, name, kind, status, created_at, updated_at)
                 VALUES (?1, ?1, 'remote', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [id],
            )
            .unwrap();
    }

    fn archive(store: &Store, id: &str, at: &str) {
        store
            .conn()
            .execute(
                "UPDATE instances SET archived=1, archived_at=?2 WHERE id=?1",
                params![id, at],
            )
            .unwrap();
    }

    #[test]
    fn nodes_get_disjoint_subnets_and_rejected_candidates_are_skipped() {
        let fx = crate::testutil::fixture();
        let st = &fx.store;
        add_node(st, "node-a");
        add_node(st, "node-b");
        let pool: IpNet = "10.90.0.0/16".parse().unwrap();
        let l = st.next_subnet("local", &pool).unwrap().unwrap();
        assert!(st.set_node_subnet("local", &l, false).unwrap());
        // node-a 的第一个候选与它的 VPN 冲突：换下一个。
        let a1 = st.next_subnet("node-a", &pool).unwrap().unwrap();
        st.reject_subnet("node-a", &a1).unwrap();
        let a2 = st.next_subnet("node-a", &pool).unwrap().unwrap();
        assert_ne!(a1, a2);
        assert!(st.set_node_subnet("node-a", &a2, false).unwrap());
        // 被 node-a 拒绝的候选仍可给 node-b。
        let b = st.next_subnet("node-b", &pool).unwrap().unwrap();
        assert_eq!(b, a1);
        assert!(st.set_node_subnet("node-b", &b, false).unwrap());
        let all: Vec<IpNet> = st
            .node_subnets()
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        for (i, x) in all.iter().enumerate() {
            for y in &all[i + 1..] {
                assert!(!overlaps(x, y), "{x} {y}");
            }
        }
        // 已确认的网段不被覆盖；与其他节点重叠的网段被拒绝。
        assert!(!st.set_node_subnet("node-b", &a2, false).unwrap_or(false));
        assert!(st.set_node_subnet("node-b", &l, true).is_err());
    }

    #[test]
    fn concurrent_allocation_is_unique() {
        let fx = crate::testutil::fixture();
        let st = fx.store.clone();
        let net: IpNet = "10.90.5.0/24".parse().unwrap();
        let insts: Vec<Instance> = (0..12).map(|_| new_inst(&st, "local")).collect();
        let handles: Vec<_> = insts
            .into_iter()
            .map(|i| {
                let st = st.clone();
                std::thread::spawn(move || st.ensure_address(&i, &net).unwrap())
            })
            .collect();
        let got: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let set: HashSet<&String> = got.iter().collect();
        assert_eq!(set.len(), got.len(), "{got:?}");
        assert!(!got.contains(&"10.90.5.1".to_string()), "网关不分配");
        assert!(!got.contains(&"10.90.5.0".to_string()));
        assert!(!got.contains(&"10.90.5.255".to_string()));
    }

    #[test]
    fn concurrent_reclaim_for_one_instance_releases_only_one_address() {
        let fx = crate::testutil::fixture();
        let st = &fx.store;
        let net: IpNet = "10.91.0.0/29".parse().unwrap();
        for day in 1..=5 {
            let i = new_inst(st, "local");
            st.ensure_address(&i, &net).unwrap();
            archive(st, &i.id, &format!("2026-01-0{day}T00:00:00Z"));
        }
        let i = new_inst(st, "local");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    assert_eq!(st.ensure_address(&i, &net).unwrap(), "10.91.0.2");
                });
            }
        });
        let n: i64 = st
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM instances WHERE archived=1 AND address IS NOT NULL",
                (),
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 4);
    }

    #[test]
    fn archive_keeps_address_and_exhaustion_reclaims_oldest_archived() {
        let fx = crate::testutil::fixture();
        let st = &fx.store;
        // /29：可用 .2 到 .6，共 5 个。
        let net: IpNet = "10.91.0.0/29".parse().unwrap();
        let insts: Vec<Instance> = (0..5).map(|_| new_inst(st, "local")).collect();
        let addrs: Vec<String> = insts
            .iter()
            .map(|i| st.ensure_address(i, &net).unwrap())
            .collect();
        assert_eq!(addrs[0], "10.91.0.2");
        // 归档后地址保留，再次分配仍是原地址。
        archive(st, &insts[1].id, "2026-02-01T00:00:00Z");
        archive(st, &insts[3].id, "2026-01-01T00:00:00Z");
        assert_eq!(st.ensure_address(&insts[1], &net).unwrap(), addrs[1]);
        // 用尽：回收归档最早的（insts[3]），未归档实例的地址不动。
        let extra = new_inst(st, "local");
        assert_eq!(st.ensure_address(&extra, &net).unwrap(), addrs[3]);
        assert_eq!(st.get_instance(&insts[3].id).unwrap().address, None);
        for i in [0, 1, 2, 4] {
            assert_eq!(
                st.get_instance(&insts[i].id).unwrap().address.as_deref(),
                Some(addrs[i].as_str())
            );
        }
        // 再用尽：回收下一个归档的（insts[1]）；之后没有可回收的。
        let extra2 = new_inst(st, "local");
        assert_eq!(st.ensure_address(&extra2, &net).unwrap(), addrs[1]);
        let extra3 = new_inst(st, "local");
        let e = st.ensure_address(&extra3, &net).unwrap_err();
        assert!(e.to_string().contains("address_exhausted"), "{e}");
    }

    #[test]
    fn reused_addresses_come_last() {
        let fx = crate::testutil::fixture();
        let st = &fx.store;
        let net: IpNet = "10.91.1.0/24".parse().unwrap();
        st.conn()
            .execute(
                "INSERT INTO used_addresses (address, released_at) VALUES ('10.91.1.2', '2026-01-01T00:00:00Z')",
                (),
            )
            .unwrap();
        let i = new_inst(st, "local");
        assert_eq!(st.ensure_address(&i, &net).unwrap(), "10.91.1.3");
    }

    #[test]
    fn legacy_addresses_are_adopted() {
        let fx = crate::testutil::fixture();
        let st = &fx.store;
        let net: IpNet = crate::config::LEGACY_SUBNET.parse().unwrap();
        let i = new_inst(st, "local");
        let (e, _) = st.begin_boot(&i.id).unwrap();
        st.finish_boot(
            &i.id,
            e,
            serde_json::json!({"reason": "first_start", "lan_address": "10.88.0.9"}),
        )
        .unwrap();
        assert_eq!(st.adopt_legacy_addresses(&net).unwrap(), 1);
        assert_eq!(
            st.get_instance(&i.id).unwrap().address.as_deref(),
            Some("10.88.0.9")
        );
        // 新实例不会分到这个地址。
        let j = new_inst(st, "local");
        assert_ne!(st.ensure_address(&j, &net).unwrap(), "10.88.0.9");
    }

    #[test]
    fn candidates_and_pick() {
        let pool: IpNet = "10.90.0.0/16".parse().unwrap();
        let taken: Vec<IpNet> = vec![
            "10.90.0.0/24".parse().unwrap(),
            "10.90.2.0/23".parse().unwrap(),
        ];
        let c = subnet_candidates(&pool, &taken);
        assert_eq!(c[0].to_string(), "10.90.1.0/24");
        assert_eq!(c[1].to_string(), "10.90.4.0/24");
        let net: IpNet = "10.90.1.0/24".parse().unwrap();
        let u: Vec<String> = usable(&net).map(|a| a.to_string()).collect();
        assert_eq!(u.first().unwrap(), "10.90.1.2");
        assert_eq!(u.last().unwrap(), "10.90.1.254");
        assert_eq!(u.len(), 253);
        let mut t = HashSet::new();
        t.insert("10.90.1.2".to_string());
        let rel = vec!["10.90.1.3".to_string()];
        assert_eq!(pick(&net, &t, &rel).as_deref(), Some("10.90.1.4"));
        // 全部用过时取回收最早的。
        let t: HashSet<String> = usable(&net)
            .map(|a| a.to_string())
            .filter(|a| a != "10.90.1.3")
            .collect();
        assert_eq!(pick(&net, &t, &rel).as_deref(), Some("10.90.1.3"));
        let t: HashSet<String> = usable(&net).map(|a| a.to_string()).collect();
        assert_eq!(pick(&net, &t, &rel), None);
    }
}
