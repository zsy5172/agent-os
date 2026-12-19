//! 子网冲突检查（20，nodes.md 第 4 批的“冲突检查”）。判定是纯函数，便于测试。

use std::net::{IpAddr, Ipv4Addr};

use ipnet::{IpNet, Ipv4Net};

use crate::addresses::overlaps;

/// 本机的一个接口地址。
#[derive(Debug, Clone)]
pub struct Iface {
    pub name: String,
    pub net: IpNet,
}

/// 一条 IPv4 路由。
#[derive(Debug, Clone)]
pub struct Route {
    pub dev: String,
    pub net: Ipv4Net,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Verdict {
    pub conflicts: Vec<String>,
    pub warnings: Vec<String>,
}

/// 判定 `subnet` 能否在本机使用。`bridge` 是本项目的网桥名，它上面的地址和路由不算冲突。
pub fn check(
    subnet: &IpNet,
    bridge: &str,
    ifaces: &[Iface],
    routes: &[Route],
    main: &[IpAddr],
) -> Verdict {
    let mut v = Verdict::default();
    for i in ifaces {
        if i.name == bridge {
            continue;
        }
        if overlaps(&i.net.trunc(), subnet) {
            v.conflicts
                .push(format!("接口 {} 的地址 {} 与 {subnet} 重叠", i.name, i.net));
        }
    }
    for r in routes {
        if r.dev == bridge {
            continue;
        }
        let rn = IpNet::V4(r.net);
        if !overlaps(&rn, subnet) {
            continue;
        }
        if r.net.prefix_len() >= subnet.prefix_len() {
            v.conflicts
                .push(format!("经 {} 的路由 {} 与 {subnet} 重叠", r.dev, r.net));
        } else {
            v.warnings
                .push(format!("经 {} 的路由 {} 比 {subnet} 宽", r.dev, r.net));
        }
    }
    for a in main {
        if subnet.contains(a) {
            v.conflicts.push(format!("Main 的地址 {a} 在 {subnet} 里"));
        }
    }
    v
}

/// 读本机接口（`if-addrs`），只取 IPv4。
pub fn host_ifaces() -> Vec<Iface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => Ipv4Net::with_netmask(a.ip, a.netmask).ok().map(|n| Iface {
                name: i.name.clone(),
                net: IpNet::V4(n),
            }),
            _ => None,
        })
        .collect()
}

/// 解析 `/proc/net/route`：目标和掩码是小端十六进制。
pub fn parse_routes(text: &str) -> Vec<Route> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 8 {
                return None;
            }
            let dst = u32::from_str_radix(f[1], 16).ok()?;
            let mask = u32::from_str_radix(f[7], 16).ok()?;
            let net = Ipv4Net::with_netmask(
                Ipv4Addr::from(dst.swap_bytes()),
                Ipv4Addr::from(mask.swap_bytes()),
            )
            .ok()?;
            Some(Route {
                dev: f[0].to_string(),
                net: net.trunc(),
            })
        })
        .collect()
}

pub fn host_routes() -> Vec<Route> {
    std::fs::read_to_string("/proc/net/route")
        .map(|t| parse_routes(&t))
        .unwrap_or_default()
}

/// 用本机的接口和路由判定。
pub fn check_host(subnet: &IpNet, bridge: &str, main: &[IpAddr]) -> Verdict {
    check(subnet, bridge, &host_ifaces(), &host_routes(), main)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> IpNet {
        s.parse().unwrap()
    }

    #[test]
    fn verdicts() {
        let ifaces = vec![
            Iface {
                name: "eth0".into(),
                net: n("192.168.1.10/24"),
            },
            Iface {
                name: "cni-podman0".into(),
                net: n("10.88.0.1/16"),
            },
            Iface {
                name: "aos0".into(),
                net: n("10.90.1.1/24"),
            },
        ];
        let routes = vec![
            Route {
                dev: "eth0".into(),
                net: "0.0.0.0/0".parse().unwrap(),
            },
            Route {
                dev: "tun0".into(),
                net: "10.0.0.0/8".parse().unwrap(),
            },
            Route {
                dev: "tun0".into(),
                net: "10.90.2.0/24".parse().unwrap(),
            },
            Route {
                dev: "aos0".into(),
                net: "10.90.1.0/24".parse().unwrap(),
            },
        ];
        // 本项目网桥自己的地址和路由不算冲突；宽路由只告警。
        let v = check(&n("10.90.1.0/24"), "aos0", &ifaces, &routes, &[]);
        assert!(v.conflicts.is_empty(), "{v:?}");
        assert_eq!(v.warnings.len(), 2, "{v:?}");
        // VPN 推送的同网段路由：冲突。
        let v = check(&n("10.90.2.0/24"), "aos0", &ifaces, &routes, &[]);
        assert_eq!(v.conflicts.len(), 1, "{v:?}");
        // podman 的网桥：冲突。
        let v = check(&n("10.88.0.0/16"), "aos0", &ifaces, &routes, &[]);
        assert!(
            v.conflicts.iter().any(|c| c.contains("cni-podman0")),
            "{v:?}"
        );
        // Main 的地址落在子网里：冲突。
        let v = check(
            &n("192.168.5.0/24"),
            "aos0",
            &[],
            &[],
            &["192.168.5.9".parse().unwrap()],
        );
        assert_eq!(v.conflicts.len(), 1);
    }

    #[test]
    fn parses_proc_route() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
tun0\t0000000A\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0\n";
        let r = parse_routes(text);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].net.to_string(), "0.0.0.0/0");
        assert_eq!(r[1].net.to_string(), "192.168.1.0/24");
        assert_eq!(r[2].net.to_string(), "10.0.0.0/8");
    }
}
