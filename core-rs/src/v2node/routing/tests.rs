use super::matcher::*;
use super::*;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn host(name: &str, port: u16) -> NetLocation {
    NetLocation::new(Address::Hostname(name.into()), port)
}

fn ip(text: &str, port: u16) -> NetLocation {
    let ip: IpAddr = text.parse().unwrap();
    NetLocation::new(
        match ip {
            IpAddr::V4(v4) => Address::Ipv4(v4),
            IpAddr::V6(v6) => Address::Ipv6(v6),
        },
        port,
    )
}

/// The installed geodata (as v2node ships it), when present.
fn assets() -> bool {
    let dir = std::path::PathBuf::from("/usr/local/v2node");
    if !dir.join("geosite.dat").exists() || !dir.join("geoip.dat").exists() {
        eprintln!("skipped: no geodata in {}", dir.display());
        return false;
    }
    let _ = geodata::TEST_ASSET_DIR.set(dir);
    true
}

#[test]
fn port_lists_follow_xray() {
    for (text, port, matched) in [
        ("25,465", 25, true),
        ("25,465", 465, true),
        ("25,465", 26, false),
        ("1000-2000", 1500, true),
        ("1000-2000", 2001, false),
        (" 80 , 443 ", 443, true),
        ("2000-1000", 1500, false), // reversed: never matches
        ("080-090", 85, true),      // ranges go through ParseUint
        ("", 0, false),             // empty list: never matches
        ("0", 0, true),
        ("65535", 65535, true),
    ] {
        let list = parse_port_list(text).unwrap();
        assert_eq!(list.matches(port), matched, "{text} {port}");
    }
    for bad in [
        "080", "65536", "1-70000", "a", "-5", "+5", "1e2", "1.0", "5-",
    ] {
        assert!(parse_port_list(bad).is_err(), "{bad}");
    }
}

#[test]
fn domain_rule_syntax() {
    let matcher = parse_domain_rules(
        &strings(&[
            "example.org",
            "domain:ads.com",
            "full:exact.net",
            "keyword:tracker",
            "regexp:^cdn[0-9]+\\.test\\.io$",
            "dotless:intra",
        ]),
        DomainKind::Substr,
    )
    .unwrap()
    .unwrap();
    for (domain, matched) in [
        ("example.org", true),
        ("www.example.org", true),
        ("example.org.evil.com", true), // plain = substring
        ("EXAMPLE.ORG", true),
        ("ads.com", true),
        ("x.ads.com", true),
        ("badads.com", false),
        ("exact.net", true),
        ("a.exact.net", false),
        ("my-tracker-1.io", true),
        ("cdn12.test.io", true),
        ("CDN12.test.io", true), // input lowercased first
        ("cdn.test.io", false),
        ("myintranet", true),
        ("intranet.corp", false),
        ("other.com", false),
    ] {
        assert_eq!(matcher.matches(domain), matched, "{domain}");
    }
    assert!(
        parse_domain_rules(&[], DomainKind::Substr)
            .unwrap()
            .is_none()
    );
    for bad in [
        "regexp:(",
        "dotless:a.b",
        "geosite:",
        "ext::cn",
        "geosite:cn@",
        "geosite:cn@@ads",
    ] {
        assert!(
            parse_domain_rules(&strings(&[bad]), DomainKind::Substr).is_err(),
            "{bad}"
        );
    }
    // Regexes are case-sensitive against the lowercased domain.
    let upper = parse_domain_rules(&strings(&["regexp:^A"]), DomainKind::Substr)
        .unwrap()
        .unwrap();
    assert!(!upper.matches("a.com") && !upper.matches("A.com"));
}

#[test]
fn ip_rule_syntax() {
    let matcher = parse_ip_rules(&strings(&["10.0.0.0/8", "1.2.3.4", "2001:db8::/32"]))
        .unwrap()
        .unwrap();
    for (text, matched) in [
        ("10.1.2.3", true),
        ("11.0.0.1", false),
        ("1.2.3.4", true),
        ("1.2.3.5", false),
        ("2001:db8::1", true),
        ("::ffff:10.0.0.1", true), // IPv4-mapped counts as IPv4
        ("2001:db9::1", false),
    ] {
        assert_eq!(matcher.matches(text.parse().unwrap()), matched, "{text}");
    }
    // "!" reverses within the family that has entries only.
    let not_private = parse_ip_rules(&strings(&["!10.0.0.0/8"])).unwrap().unwrap();
    assert!(not_private.matches("8.8.8.8".parse().unwrap()));
    assert!(!not_private.matches("10.0.0.1".parse().unwrap()));
    assert!(!not_private.matches("2001:db8::1".parse().unwrap()));
    let double = parse_ip_rules(&strings(&["!!10.0.0.0/8"]))
        .unwrap()
        .unwrap();
    assert!(double.matches("10.0.0.1".parse().unwrap()));
    for bad in [
        "10.0.0.0/33",
        "::/129",
        "example.com",
        "1.2.3.4/x",
        "geoip:",
        "ext:geoip.dat:",
    ] {
        assert!(parse_ip_rules(&strings(&[bad])).is_err(), "{bad}");
    }
    assert!(parse_ip_rules(&[]).unwrap().is_none());
    // A missing prefix after "/" is the whole address, as xray's strings.Cut.
    assert!(
        parse_ip_rules(&strings(&["1.2.3.4/"]))
            .unwrap()
            .unwrap()
            .matches("1.2.3.4".parse().unwrap())
    );
}

#[test]
fn private_addresses_are_xrays() {
    let private = private_ips();
    for blocked in [
        "127.0.0.1",
        "10.0.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "255.255.255.255",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(private.matches(blocked.parse().unwrap()), "{blocked}");
    }
    for open in ["1.1.1.1", "8.8.8.8", "2606:4700::1111", "192.0.0.100"] {
        assert!(!private.matches(open.parse().unwrap()), "{open}");
    }
}

#[test]
fn geodata_from_the_installed_files() {
    if !assets() {
        return;
    }
    let cn = parse_ip_rules(&strings(&["geoip:cn"])).unwrap().unwrap();
    assert!(cn.len() > 1000);
    assert!(cn.matches("114.114.114.114".parse().unwrap()));
    assert!(!cn.matches("8.8.8.8".parse().unwrap()));
    let private = parse_ip_rules(&strings(&["geoip:private"]))
        .unwrap()
        .unwrap();
    assert!(private.matches("192.168.0.1".parse().unwrap()));
    let not_cn = parse_ip_rules(&strings(&["geoip:!cn"])).unwrap().unwrap();
    assert!(not_cn.matches("8.8.8.8".parse().unwrap()));
    assert!(!not_cn.matches("114.114.114.114".parse().unwrap()));
    assert!(parse_ip_rules(&strings(&["geoip:nosuchcode"])).is_err());

    let google = parse_domain_rules(&strings(&["geosite:google"]), DomainKind::Substr)
        .unwrap()
        .unwrap();
    assert!(google.matches("www.google.com"));
    assert!(google.matches("youtube.com") || google.matches("gmail.com"));
    assert!(!google.matches("example.org"));
    // Attributes filter the code's domains; ext: names the file.
    let ads = parse_domain_rules(
        &strings(&["ext:geosite.dat:category-ads-all"]),
        DomainKind::Substr,
    )
    .unwrap()
    .unwrap();
    assert!(ads.matches("doubleclick.net"));
    assert!(
        !parse_domain_rules(&strings(&["geosite:cn@nosuchattr"]), DomainKind::Substr)
            .unwrap()
            .unwrap()
            .matches("baidu.com")
    );
    // geosite regexes use RE2's ASCII classes (\w).
    let regex = parse_domain_rules(&strings(&["regexp:^a\\w+\\.com$"]), DomainKind::Substr)
        .unwrap()
        .unwrap();
    assert!(regex.matches("abc_1.com") && !regex.matches("a.com"));
    assert!(parse_domain_rules(&strings(&["geosite:nosuchcode"]), DomainKind::Substr).is_err());
    assert!(parse_domain_rules(&strings(&["ext:nosuchfile.dat:cn"]), DomainKind::Substr).is_err());
}

fn fixture_routes() -> Vec<Route> {
    // mockpanel fixtures-nodes/vmess-grpc.json: every route kind.
    let body: Value = serde_json::from_str(
        r#"{"routes":[
        {"id":1,"match":["example.org","domain:ads.com"],"action":"block","action_value":null},
        {"id":2,"match":["10.0.0.0/8"],"action":"block_ip"},
        {"id":3,"match":["25","465"],"action":"block_port"},
        {"id":4,"match":["bittorrent"],"action":"protocol"},
        {"id":5,"match":["domain:netflix.com"],"action":"dns","action_value":"8.8.8.8"},
        {"id":6,"match":[],"action":"dns","action_value":"1.1.1.1"},
        {"id":7,"match":["openai.com"],"action":"route","action_value":"{\"tag\":\"wg_out\",\"protocol\":\"freedom\",\"settings\":{\"domainStrategy\":\"UseIPv4\"}}"},
        {"id":8,"match":["1.2.3.0/24"],"action":"route_ip","action_value":"{\"tag\":\"wg_out\",\"protocol\":\"freedom\"}"},
        {"id":9,"match":[],"action":"default_out","action_value":"{\"tag\":\"direct2\",\"protocol\":\"freedom\"}"},
        {"id":10,"match":["x"],"action":"unknown_action"},
        {"id":11,"match":["y"],"action":"route","action_value":"not json"}]}"#,
    )
    .unwrap();
    routes(&body)
}

#[test]
fn routes_decode_like_go() {
    let parsed = fixture_routes();
    assert_eq!(parsed.len(), 11);
    assert_eq!(
        parsed[0].matches,
        strings(&["example.org", "domain:ads.com"])
    );
    assert_eq!(parsed[0].action_value, None);
    assert_eq!(parsed[4].action_value.as_deref(), Some("8.8.8.8"));
    let odd: Value = serde_json::from_str(
        r#"{"routes":[{"id":1,"match":"x","action":"block"},{"action":"block"}]}"#,
    )
    .unwrap();
    assert_eq!(
        routes(&odd),
        vec![Route {
            action: "block".into(),
            ..Route::default()
        }]
    );
}

#[test]
fn rules_apply_in_order_per_node() {
    let routing = Routing::build(&[("node-a".into(), fixture_routes())], true).unwrap();
    let rules = routing.rules.get("node-a").unwrap().clone();
    let pick = |destination: NetLocation, network: Network, protocol: Option<&str>| {
        routing
            .pick(&rules, &destination, network, protocol)
            .0
            .to_string()
    };
    use Network::{Tcp, Udp};
    for (destination, network, protocol, tag) in [
        (host("www.example.org", 443), Tcp, None, "block"),
        (host("x.ads.com", 80), Tcp, None, "block"),
        (ip("10.1.1.1", 443), Tcp, None, "block"),
        (host("mail.test", 25), Tcp, None, "block"),
        (ip("1.1.1.1", 465), Tcp, None, "block"),
        (ip("1.1.1.1", 6881), Tcp, Some("bittorrent"), "block"),
        (host("openai.com", 443), Tcp, None, "wg_out"),
        (ip("1.2.3.4", 443), Tcp, None, "wg_out"),
        // default_out catches everything else of the node.
        (host("other.com", 443), Tcp, Some("tls"), "direct2"),
        (ip("1.2.4.4", 443), Udp, None, "direct2"),
        // udp 53 goes to dns_out before the node's rules.
        (ip("10.0.0.1", 53), Udp, None, "dns_out"),
        (ip("10.0.0.1", 53), Tcp, None, "block"),
        // AsIs: a domain never matches IP rules and an IP never matches domain rules.
        (host("10.0.0.1", 443), Tcp, None, "direct2"),
    ] {
        assert_eq!(
            pick(destination.clone(), network, protocol),
            tag,
            "{destination}"
        );
    }
    // Another node has none of these rules.
    let other: Vec<Rule> = Vec::new();
    // The default outbound is not picked by a rule (`>>` in the access log); dns_out is.
    assert_eq!(
        routing.pick(&other, &host("www.example.org", 443), Tcp, None),
        ("Default", false)
    );
    assert_eq!(
        routing.pick(&other, &ip("1.1.1.1", 53), Udp, None),
        ("dns_out", true)
    );
    // The outbound built for the first "wg_out" is kept (UseIPv4); "not json" was skipped.
    assert!(matches!(
        routing.outbounds.get("wg_out"),
        Some(Outbound::Freedom(Freedom {
            strategy: Strategy::Ip {
                v4: true,
                v6: false,
                ..
            },
            ..
        }))
    ));
    assert_eq!(routing.outbounds.len(), 5);
    // DNS servers are global: localhost, then the routes' servers.
    assert_eq!(
        routing.dns.server_order("www.netflix.com"),
        strings(&["8.8.8.8", "localhost", "1.1.1.1"])
    );
    assert_eq!(
        routing.dns.server_order("example.com"),
        strings(&["localhost", "1.1.1.1"])
    );
    assert_eq!(
        routing.dns.server_order("printer.lan"),
        strings(&["localhost", "1.1.1.1"])
    );
}

#[test]
fn empty_matches_and_odd_routes() {
    let route = |action: &str, matches: &[&str], value: Option<&str>| Route {
        matches: strings(matches),
        action: action.into(),
        action_value: value.map(str::to_string),
    };
    // An empty block matches all of the node's traffic; an empty block_port none of it.
    let routing = Routing::build(
        &[
            ("a".into(), vec![route("block", &[], None)]),
            ("b".into(), vec![route("block_port", &[], None)]),
            ("c".into(), vec![route("protocol", &["", "tls"], None)]),
        ],
        true,
    )
    .unwrap();
    let pick = |tag: &str, destination: NetLocation, protocol: Option<&str>| {
        routing
            .pick(
                routing.rules.get(tag).unwrap(),
                &destination,
                Network::Tcp,
                protocol,
            )
            .0
            .to_string()
    };
    assert_eq!(pick("a", host("any.com", 1), None), "block");
    assert_eq!(pick("b", host("any.com", 1), None), "Default");
    assert_eq!(pick("c", host("any.com", 1), Some("tls")), "block");
    assert_eq!(pick("c", host("any.com", 1), Some("http1")), "Default");
    assert_eq!(pick("c", host("any.com", 1), None), "Default");

    // What makes xray's router or DNS fail to build is refused.
    for (routes, reason) in [
        (
            vec![route("block", &["regexp:("], None)],
            "illegal domain rule",
        ),
        (
            vec![route("block_ip", &["300.0.0.1"], None)],
            "illegal ip rule",
        ),
        (vec![route("block_port", &["99999"], None)], "invalid port"),
        (
            vec![route("route", &["x"], Some(r#"{"protocol":"freedom"}"#))],
            "neither outboundTag",
        ),
    ] {
        let error = Routing::build(&[("n".into(), routes)], true).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }

    // What xray serves and this core does not never refuses the nodes: such DNS servers fail
    // their queries (the next servers answer), such outbounds close their traffic.
    let routing = Routing::build(
        &[(
            "n".into(),
            vec![
                route("dns", &[], Some("fakedns")),
                route("dns", &["domain:lan"], Some("quic+local://dns.adguard.com")),
                route("dns", &[], Some("h2c://dns.example/dns-query")),
                route(
                    "route",
                    &["grpc.com"],
                    Some(
                        r#"{"tag":"g","protocol":"vless","settings":{"address":"a","port":1,"id":"x","encryption":"none"},"streamSettings":{"network":"grpc"}}"#,
                    ),
                ),
                route("block", &["blocked.com"], None),
            ],
        )],
        true,
    )
    .unwrap();
    assert!(matches!(
        routing.outbounds.get("g"),
        Some(Outbound::Unavailable(reason)) if reason.contains("grpc")
    ));
    assert_eq!(
        routing.dns.server_order("example.com"),
        strings(&["localhost", "fakedns", "h2c://dns.example/dns-query"])
    );

    // An outbound xray fails to build leaves its rule pointing nowhere: the traffic is closed.
    let routing = Routing::build(
        &[(
            "n".into(),
            vec![
                route(
                    "route",
                    &["bad.com"],
                    Some(r#"{"tag":"bad","protocol":"socks","settings":{}}"#),
                ),
                route("route", &["skipped.com"], Some(r#"{"tag":1}"#)),
                route("dns", &[], None),
                route("route", &["skipped2.com"], None),
            ],
        )],
        true,
    )
    .unwrap();
    let rules = routing.rules.get("n").unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(
        routing.pick(rules, &host("bad.com", 80), Network::Tcp, None),
        ("bad", true)
    );
    assert!(!routing.outbounds.contains_key("bad"));
}

#[tokio::test]
async fn missing_outbounds_and_blackholes_block() {
    let routing = Arc::new(
        Routing::build(
            &[(
                "n".into(),
                vec![
                    Route {
                        matches: strings(&["bad.com"]),
                        action: "route".into(),
                        action_value: Some(r#"{"tag":"bad","protocol":"nope"}"#.into()),
                    },
                    Route {
                        matches: strings(&["blocked.com"]),
                        action: "block".into(),
                        action_value: None,
                    },
                ],
            )],
            true,
        )
        .unwrap(),
    );
    let router = routing.router("n", "vless", true);
    assert!(router.sniffing());
    for destination in [
        host("bad.com", 80),
        host("blocked.com", 443),
        ip("127.0.0.1", 80),
    ] {
        let decision = router
            .route(RouteRequest::new(destination.clone(), Network::Tcp))
            .await;
        assert!(
            matches!(decision, Ok(ExternalDecision::Block)),
            "{destination}"
        );
    }
    // dns_out is answered locally.
    let decision = router
        .route(RouteRequest::new(ip("8.8.8.8", 53), Network::Udp))
        .await;
    assert!(matches!(decision, Ok(ExternalDecision::LocalDns(_))));
    // AnyTLS inbounds are not blocked from private addresses; VLESS ones are.
    let anytls = routing.router("n", "anytls", false);
    assert!(!anytls.sniffing());
    let decision = anytls
        .route(RouteRequest::new(ip("127.0.0.1", 80), Network::Tcp))
        .await;
    assert!(matches!(decision, Ok(ExternalDecision::Forward { .. })));
}

#[tokio::test]
async fn freedom_final_rules_loopback_and_unavailable_outbounds() {
    let route = |matches: &[&str], value: &str| Route {
        matches: strings(matches),
        action: "route".into(),
        action_value: Some(value.into()),
    };
    let routing = Arc::new(
        Routing::build(
            &[
                (
                    "n".into(),
                    vec![
                        // finalRules: allow one private range before the default private
                        // block, block a public port.
                        route(
                            &["full:final.test"],
                            r#"{"tag":"f","protocol":"freedom","settings":{"redirect":"127.0.0.1:0",
                            "finalRules":[{"action":"allow","ip":["127.0.0.0/8"],"network":"tcp"}]}}"#,
                        ),
                        route(
                            &["full:port.test"],
                            r#"{"tag":"p","protocol":"freedom","settings":{"redirect":"1.1.1.1:0",
                            "finalRules":[{"action":"block","port":"25,465"}]}}"#,
                        ),
                        route(
                            &["full:loop.test"],
                            r#"{"tag":"lo","protocol":"loopback","settings":{"inboundTag":"other"}}"#,
                        ),
                        route(
                            &["full:gone.test"],
                            r#"{"tag":"u","protocol":"tuic","settings":{}}"#,
                        ),
                    ],
                ),
                (
                    "other".into(),
                    vec![Route {
                        matches: strings(&["full:loop.test"]),
                        action: "block".into(),
                        action_value: None,
                    }],
                ),
            ],
            true,
        )
        .unwrap(),
    );
    let router = routing.router("n", "vless", false);
    let decide = |destination: NetLocation, network: Network| {
        let router = router.clone();
        async move {
            match router.route(RouteRequest::new(destination, network)).await {
                Ok(ExternalDecision::Block) => "block",
                Ok(ExternalDecision::Forward { .. }) => "forward",
                Ok(ExternalDecision::LocalDns(_)) => "dns",
                Err(_) => "error",
            }
        }
    };
    // The allow rule beats the VLESS private block, for TCP only.
    assert_eq!(
        decide(host("final.test", 80), Network::Tcp).await,
        "forward"
    );
    assert_eq!(decide(host("final.test", 80), Network::Udp).await, "block");
    assert_eq!(decide(host("port.test", 25), Network::Tcp).await, "block");
    assert_eq!(
        decide(host("port.test", 443), Network::Tcp).await,
        "forward"
    );
    // loopback: routed again with the rules of "other", which block it.
    assert_eq!(decide(host("loop.test", 80), Network::Tcp).await, "block");
    // An outbound xray builds and this core cannot serve closes its traffic.
    assert_eq!(decide(host("gone.test", 80), Network::Tcp).await, "block");
    assert!(matches!(
        routing.outbounds.get("u"),
        Some(Outbound::Unavailable(_))
    ));
}

#[test]
fn xray_uuid_mapping() {
    for (id, uuid) in [
        (
            "b831381d-6324-4d53-ad4f-8cda48b30811",
            "b831381d-6324-4d53-ad4f-8cda48b30811",
        ),
        (
            "B831381D63244D53AD4F8CDA48B30811",
            "b831381d-6324-4d53-ad4f-8cda48b30811",
        ),
        // Text of 1-30 bytes: uuid.NewSHA1(zero namespace, text), as xray's StringToUUID.
        ("example", "feb54431-301b-52bb-a6dd-e1e93e81bb9e"),
    ] {
        assert_eq!(outbound::xray_uuid(id).unwrap(), uuid, "{id}");
    }
    for id in [
        "",
        "0123456789012345678901234567890",
        "zzzzzzzz-6324-4d53-ad4f-8cda48b30811",
    ] {
        assert!(outbound::xray_uuid(id).is_err(), "{id}");
    }
}

#[test]
fn name_server_forms() {
    use dns::{ServerForm, parse_server};
    for (address, form) in [
        ("localhost", ServerForm::Local),
        (
            "8.8.8.8",
            ServerForm::Udp {
                host: "8.8.8.8".into(),
                port: 53,
            },
        ),
        (
            "2001:4860:4860::8888",
            ServerForm::Udp {
                host: "2001:4860:4860::8888".into(),
                port: 53,
            },
        ),
        (
            "dns.google",
            ServerForm::Udp {
                host: "dns.google".into(),
                port: 53,
            },
        ),
        (
            "tcp://1.1.1.1",
            ServerForm::Tcp {
                host: "1.1.1.1".into(),
                port: 53,
            },
        ),
        (
            "tcp+local://127.0.0.1:35053",
            ServerForm::Tcp {
                host: "127.0.0.1".into(),
                port: 35053,
            },
        ),
        (
            "https://dns.google/dns-query",
            ServerForm::Https {
                host: "dns.google".into(),
                port: 443,
                path: "/dns-query".into(),
            },
        ),
        (
            "https+local://1.1.1.1:8443/q",
            ServerForm::Https {
                host: "1.1.1.1".into(),
                port: 8443,
                path: "/q".into(),
            },
        ),
    ] {
        assert_eq!(parse_server(address).unwrap(), form, "{address}");
    }
    for address in [
        "fakedns",
        "h2c://x/dns-query",
        "h2c+local://x",
        "quic+local://x",
    ] {
        assert!(
            matches!(parse_server(address), Ok(ServerForm::Unavailable(_))),
            "{address}"
        );
    }
}

#[tokio::test]
async fn dns_out_answers_without_relaying() {
    use hickory_resolver::proto::op::{Message, Query, ResponseCode};
    use hickory_resolver::proto::rr::{Name, RecordType};
    let routing = Routing::build(&[], true).unwrap();
    let resolver = routing.resolver();
    let query = |record: RecordType| {
        let mut message = Message::query();
        message.metadata.id = 7;
        message.add_query(Query::query(
            Name::from_ascii("example.com.").unwrap(),
            record,
        ));
        message.to_vec().unwrap()
    };
    // Not A/AAAA: an empty NOERROR answer. AAAA without IPv6: the same.
    for record in [RecordType::TXT, RecordType::AAAA] {
        let answer = Message::from_vec(&resolver.exchange(query(record)).await.unwrap()).unwrap();
        assert_eq!(answer.metadata.id, 7);
        assert_eq!(answer.metadata.response_code, ResponseCode::NoError);
        assert!(answer.answers.is_empty());
    }
    // "localhost" names are answered by the system resolver.
    let answer = Message::from_vec(
        &resolver
            .exchange({
                let mut message = Message::query();
                message.metadata.id = 9;
                message.add_query(Query::query(
                    Name::from_ascii("localhost.").unwrap(),
                    RecordType::A,
                ));
                message.to_vec().unwrap()
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(answer.metadata.id, 9);
    assert!(!answer.answers.is_empty());
}

// A tokio test: the hysteria client binds its UDP socket when it is built (inside core_start).
#[tokio::test]
async fn outbound_shapes() {
    let resolver: Arc<dyn Resolver> = Arc::new(CachingNativeResolver::new());
    let build = |text: &str| {
        let config = outbound::decode(text).expect(text);
        outbound::build("t", &config).map(|built| match built {
            outbound::Built::Ready(outbound) => outbound,
            outbound::Built::Hop { config, .. } => match outbound::chain(&[config], &resolver) {
                Ok(group) => Outbound::Proxy(group),
                Err(e) => Outbound::Unavailable(e),
            },
        })
    };
    for text in [
        // Ids that are not UUIDs, any VMess security, vision-udp443, VLESS encryption.
        r#"{"tag":"vm","protocol":"vmess","settings":{"address":"1.2.3.4","port":443,"id":"my-user","security":"zero"}}"#,
        r#"{"tag":"vl","protocol":"vless","settings":{"address":"1.2.3.4","port":443,"id":"my-user","encryption":"none","flow":"xtls-rprx-vision-udp443"},"streamSettings":{"security":"tls"}}"#,
        // REALITY, XHTTP over TLS, ignored options (mux, sendThrough, headers).
        r#"{"tag":"re","protocol":"vless","settings":{"address":"1.2.3.4","port":443,"id":"b831381d-6324-4d53-ad4f-8cda48b30811","encryption":"none","flow":"xtls-rprx-vision"},"streamSettings":{"security":"reality","realitySettings":{"serverName":"www.example.com","publicKey":"Z84J2IelR9ch3k8VtlVhhs5ycBUlXA7wHBWcBrjqnAw","shortId":"6ba85179e30d4fc2","fingerprint":"chrome"}}}"#,
        r#"{"tag":"xh","protocol":"vless","settings":{"address":"x.example","port":443,"id":"b831381d-6324-4d53-ad4f-8cda48b30811","encryption":"none"},"streamSettings":{"network":"xhttp","security":"tls","xhttpSettings":{"path":"/x","mode":"packet-up"}}}"#,
        r#"{"tag":"m","protocol":"http","settings":{"address":"1.2.3.4","port":3128,"headers":{"X-A":"b"}},"mux":{"enabled":true},"sendThrough":"10.0.0.1"}"#,
        r#"{"tag":"hy","protocol":"hysteria","settings":{"version":2,"address":"h.example","port":443},"streamSettings":{"network":"hysteria","security":"tls","hysteriaSettings":{"version":2,"auth":"pw"},"tlsSettings":{"serverName":"h.example"}}}"#,
        r#"{"tag":"s","protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":1080,"users":[{"user":"u","pass":"p"}]}]}}"#,
        r#"{"tag":"s","protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":1080,"users":[{"user":"u","pass":"p"}]}]}}"#,
        r#"{"tag":"s","protocol":"socks","settings":{"address":"127.0.0.1","port":1080}}"#,
        r#"{"tag":"h","protocol":"http","settings":{"servers":[{"address":"proxy.example","port":3128}]}}"#,
        r#"{"tag":"ss","protocol":"shadowsocks","settings":{"servers":[{"address":"1.2.3.4","port":8388,"method":"aes-256-gcm","password":"pw"}]}}"#,
        r#"{"tag":"vm","protocol":"vmess","settings":{"vnext":[{"address":"1.2.3.4","port":443,"users":[{"id":"b831381d-6324-4d53-ad4f-8cda48b30811","security":"auto"}]}]},"streamSettings":{"network":"ws","security":"tls","tlsSettings":{"serverName":"v.example"},"wsSettings":{"path":"/ws"}}}"#,
        r#"{"tag":"vl","protocol":"vless","settings":{"vnext":[{"address":"v.example","port":443,"users":[{"id":"b831381d-6324-4d53-ad4f-8cda48b30811","encryption":"none","flow":"xtls-rprx-vision"}]}]},"streamSettings":{"security":"tls"}}"#,
        r#"{"tag":"tr","protocol":"trojan","settings":{"servers":[{"address":"t.example","port":443,"password":"pw"}]},"streamSettings":{"network":"tcp","security":"tls","tlsSettings":{"allowInsecure":true}}}"#,
    ] {
        let built = build(text);
        assert!(matches!(built, Ok(Outbound::Proxy(_))), "{text}: {built:?}");
    }
    assert!(matches!(
        build(r#"{"tag":"lo","protocol":"loopback","settings":{"inboundTag":"in"}}"#),
        Ok(Outbound::Loopback(tag)) if tag == "in"
    ));
    // Freedom options it can do without are ignored, finalRules are kept.
    assert!(matches!(
        build(
            r#"{"tag":"f","protocol":"freedom","settings":{"fragment":{"packets":"tlshello"},"noises":[{"type":"rand","packet":"10"}],"proxyProtocol":2,"finalRules":[{"action":"block","ip":["geoip:private"]}]}}"#
        ),
        Ok(Outbound::Freedom(Freedom { ref final_rules, .. })) if final_rules.len() == 1
    ));
    assert!(matches!(
        build(r#"{"tag":"b","protocol":"blackhole"}"#),
        Ok(Outbound::Blackhole)
    ));
    assert!(matches!(
        build(r#"{"tag":"d","protocol":"Freedom","settings":{"redirect":"127.0.0.1:53"}}"#),
        Ok(Outbound::Freedom(Freedom {
            redirect: Some((Some(_), 53)),
            ..
        }))
    ));
    for (text, unsupported) in [
        (r#"{"tag":"x","protocol":"socks","settings":{}}"#, false),
        (r#"{"tag":"x","protocol":"nope"}"#, false),
        (
            r#"{"tag":"x","protocol":"freedom","settings":{"domainStrategy":"weird"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"vless","settings":{"address":"a","port":1,"id":"b831381d-6324-4d53-ad4f-8cda48b30811"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"shadowsocks","settings":{"address":"a","port":1,"method":"nope","password":"p"}}"#,
            false,
        ),
        // xray refuses these too: proxySettings was removed, trojan flow, unknown flow,
        // a bad encryption, an id that is not a UUID and longer than 30 bytes.
        (
            r#"{"tag":"x","protocol":"socks","settings":{"address":"a","port":1},"proxySettings":{"tag":"y"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"trojan","settings":{"address":"a","port":1,"password":"p","flow":"xtls-rprx-direct"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"vless","settings":{"address":"a","port":1,"id":"u","encryption":"none","flow":"xtls-rprx-direct"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"vless","settings":{"address":"a","port":1,"id":"u","encryption":"aes"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"vmess","settings":{"address":"a","port":1,"id":"0123456789012345678901234567890"}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"freedom","settings":{"finalRules":[{"action":"maybe"}]}}"#,
            false,
        ),
        (
            r#"{"tag":"x","protocol":"hysteria","settings":{"version":1}}"#,
            false,
        ),
        // Built by xray, not served here: the outbound closes its traffic.
        (r#"{"tag":"x","protocol":"wireguard","settings":{}}"#, true),
        (
            r#"{"tag":"x","protocol":"socks","settings":{"address":"a","port":1},"streamSettings":{"network":"grpc"}}"#,
            true,
        ),
        (
            r#"{"tag":"x","protocol":"socks","settings":{"address":"a","port":1},"streamSettings":{"network":"httpupgrade"}}"#,
            true,
        ),
        (
            r#"{"tag":"x","protocol":"socks","settings":{"address":"a","port":1},"streamSettings":{"tcpSettings":{"header":{"type":"http"}}}}"#,
            true,
        ),
    ] {
        let error = build(text).unwrap_err();
        assert_eq!(
            matches!(error, BuildError::Unsupported(_)),
            unsupported,
            "{text}: {error:?}"
        );
    }
    // What json.Unmarshal rejects skips the route.
    for text in [
        "not json",
        "[]",
        r#"{"tag":1}"#,
        r#"{"streamSettings":"x"}"#,
    ] {
        assert!(outbound::decode(text).is_none(), "{text}");
    }
}

#[tokio::test]
async fn freedom_private_block_log_matches_go_run() {
    let routing = Arc::new(Routing::build(&[], true).unwrap());
    let router = routing.router("n", "vless", false);
    for (destination, network, target) in [
        (ip("10.0.0.1", 443), Network::Tcp, "tcp:10.0.0.1:443"),
        (host("localhost", 123), Network::Udp, "udp:127.0.0.1:123"),
    ] {
        let capture = crate::logging::test_capture::Capture::with_levels();
        let result = router.route(RouteRequest::new(destination, network)).await;
        assert!(matches!(result, Ok(ExternalDecision::Block)));
        let logs = capture.finish();
        assert!(!logs.contains("WARN "), "{logs}");
        assert!(
            logs.lines()
                .any(|line| line == format!("INFO target blocked by a finalrule: {target}")),
            "{logs}"
        );
    }
}

#[tokio::test]
async fn freedom_final_rule_log_level_is_respected() {
    for (setting, level) in [
        ("", "INFO"),
        ("debug", "DEBUG"),
        ("warning", "WARN"),
        ("error", "ERROR"),
        ("none", ""),
    ] {
        let config = serde_json::json!({"protocol":"freedom", "settings":{"finalRules":[{"action":"block", "logLevel":setting}]}});
        let outbound::Built::Ready(Outbound::Freedom(freedom)) =
            outbound::build("f", config.as_object().unwrap()).unwrap()
        else {
            panic!()
        };
        let routing = Routing::build(&[], true).unwrap();
        let capture = crate::logging::test_capture::Capture::with_levels();
        let result = routing
            .freedom(&freedom, ip("::1", 443), Network::Tcp, false)
            .await;
        assert!(matches!(result, Ok(ExternalDecision::Block)));
        let logs = capture.finish();
        if level.is_empty() {
            assert!(logs.is_empty(), "{logs}");
        } else {
            assert_eq!(
                logs.trim(),
                format!("{level} target blocked by a finalrule: tcp:[::1]:443")
            );
        }
    }
}
