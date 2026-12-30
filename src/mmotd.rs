use std::env;
use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TYPES: &[&str] = &["java", "legacy", "bedrock", "nethernet", "qbasic", "qfull", "raw"];
const DEFAULT_JAVA_PORT: u16 = 25565;
const DEFAULT_BEDROCK_PORT: u16 = 19132;
const RECEIVE_LIMIT: u64 = 1 << 20;
const PROTOCOL_VERSION: i32 = 47;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_JSON_DEPTH: usize = 128;
const MAX_RESOLV_CONF: u64 = 64 * 1024;
const MAX_CURL_OUTPUT: usize = 2 * 1024 * 1024;

struct Config {
    host: String,
    port: Option<u16>,
    type_name: Option<String>,
}

#[derive(Default)]
struct StatusInfo {
    edition: &'static str,
    software: Option<String>,
    description: Option<String>,
    version: Option<String>,
    protocol: Option<i64>,
    online: Option<i64>,
    max: Option<i64>,
    players: Vec<(String, Option<String>)>,
    srv: Option<SrvInfo>,
}

struct SrvInfo {
    name: String,
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    let cfg = match parse_args(&args) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{}", strip_formatting(&err));
            std::process::exit(1);
        }
    };

    if let Some(type_name) = &cfg.type_name {
        match lookup(&cfg, type_name) {
            Ok(info) => print!("{}", render(&info)),
            Err(err) => {
                eprintln!("{}: {}", type_name, strip_formatting(&err));
                std::process::exit(1);
            }
        }
        return;
    }

    let mut errors = Vec::new();

    for type_name in TYPES {
        match lookup(&cfg, type_name) {
            Ok(info) => {
                print!("{}", render(&info));
                return;
            }
            Err(err) => errors.push(format!("{}: {}", type_name, err)),
        }
    }

    for err in errors {
        eprintln!("{}", strip_formatting(&err));
    }

    std::process::exit(1);
}

fn parse_args(args: &[String]) -> Result<Config, String> {
    if args.is_empty() {
        return Err("missing host argument".to_string());
    }

    let (host, port) = parse_address(&args[0]).map_err(|e| format!("invalid address: {}", e))?;

    if args.len() > 2 {
        return Err("too many arguments".to_string());
    }

    let mut type_name: Option<String> = None;

    if args.len() > 1 {
        type_name = Some(args[1].clone());
    }

    if let Some(t) = &type_name {
        if !TYPES.contains(&t.as_str()) {
            return Err(format!("unknown type: {}", t));
        }
    }

    Ok(Config { host, port, type_name })
}

fn parse_address(input: &str) -> Result<(String, Option<u16>), String> {
    if IpAddr::from_str(input).is_ok() {
        return Ok((input.to_string(), None));
    }

    if let Some(inner) = input.strip_prefix('[') {
        let Some((addr, rest)) = inner.split_once(']') else {
            return Err(format!("invalid address: {}", input));
        };

        if IpAddr::from_str(addr).is_err() {
            return Err(format!("invalid IPv6 address: {}", addr));
        }

        if rest.is_empty() {
            return Ok((addr.to_string(), None));
        }

        if let Some(port_str) = rest.strip_prefix(':') {
            let port = port_str.parse::<u16>().map_err(|_| format!("invalid port: {}", port_str))?;
            return Ok((addr.to_string(), Some(port)));
        }

        return Err(format!("invalid address: {}", input));
    }

    if input.matches(':').count() == 1 {
        let (host, port_str) = input.split_once(':').unwrap();
        let port = port_str.parse::<u16>().map_err(|_| format!("invalid port: {}", port_str))?;
        return Ok((host.to_string(), Some(port)));
    }

    if input.contains(':') {
        return Err(format!("invalid address: {}", input));
    }

    Ok((input.to_string(), None))
}

fn lookup(cfg: &Config, type_name: &str) -> Result<StatusInfo, String> {
    let mut host = cfg.host.clone();
    let mut port = cfg.port.unwrap_or(match type_name {
        "bedrock" | "nethernet" => DEFAULT_BEDROCK_PORT,
        _ => DEFAULT_JAVA_PORT,
    });
    let mut srv_info: Option<SrvInfo> = None;

    if cfg.port.is_none()
        && matches!(type_name, "java" | "legacy" | "raw" | "qbasic" | "qfull")
        && IpAddr::from_str(&host).is_err()
    {
        if let Ok(Some(record)) = lookup_srv(&host, TIMEOUT) {
            srv_info = Some(SrvInfo {
                name: format!("_minecraft._tcp.{}", host.trim_end_matches('.')),
                priority: record.priority,
                weight: record.weight,
                port: record.port,
                target: record.target.clone(),
            });
            host = record.target;
            port = record.port;
        }
    }

    let mut info = match type_name {
        "java" | "raw" => java_status(&host, port, TIMEOUT),
        "legacy" => legacy_status(&host, port, TIMEOUT),
        "bedrock" => bedrock_status(&host, port, TIMEOUT),
        "nethernet" => nethernet_status(&host, port, TIMEOUT),
        "qbasic" => query_basic(&host, port, TIMEOUT),
        "qfull" => query_full(&host, port, TIMEOUT),
        _ => Err(format!("unknown type: {}", type_name)),
    }?;

    info.srv = srv_info;
    Ok(info)
}

#[derive(Clone)]
struct SrvRecord {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

fn random_u32() -> u32 {
    if let Ok(mut f) = File::open("/dev/urandom") {
        let mut buf = [0u8; 4];
        if f.read_exact(&mut buf).is_ok() {
            return u32::from_le_bytes(buf);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    ((nanos.wrapping_mul(6364136223846793005) >> 32) ^ nanos ^ ((std::process::id() as u64) << 16))
        as u32
}

fn random_dns_id() -> u16 {
    (random_u32() & 0xFFFF) as u16
}

fn read_bounded(path: &str, limit: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn nameservers() -> Vec<IpAddr> {
    let mut paths: Vec<String> = Vec::new();

    if let Ok(prefix) = env::var("PREFIX") {
        let trimmed = prefix.trim_end_matches('/');
        if !trimmed.is_empty() && trimmed.starts_with('/') {
            paths.push(format!("{}/etc/resolv.conf", trimmed));
        }
    }

    paths.push("/etc/resolv.conf".to_string());
    paths.push("/system/etc/resolv.conf".to_string());

    for path in paths {
        let Some(content) = read_bounded(&path, MAX_RESOLV_CONF) else {
            continue;
        };

        let mut servers = Vec::new();

        for line in content.lines() {
            let line = line.trim();

            let Some(rest) = line.strip_prefix("nameserver") else {
                continue;
            };

            let Some(value) = rest.split_whitespace().next() else {
                continue;
            };

            if let Ok(ip) = IpAddr::from_str(value) {
                if !servers.contains(&ip) {
                    servers.push(ip);
                }
            }
        }

        if !servers.is_empty() {
            return servers;
        }
    }

    Vec::new()
}

fn encode_dns_name(name: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let trimmed = name.trim_end_matches('.');

    if trimmed.is_empty() {
        out.push(0);
        return Ok(());
    }

    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("invalid DNS name: {}", name));
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }

    out.push(0);
    Ok(())
}

fn select_srv_record(records: Vec<SrvRecord>) -> Option<SrvRecord> {
    if records.is_empty() {
        return None;
    }

    let min_priority = records.iter().map(|r| r.priority).min().unwrap();
    let candidates: Vec<&SrvRecord> = records.iter().filter(|r| r.priority == min_priority).collect();

    let total_weight: u32 = candidates.iter().map(|r| r.weight as u32).sum();

    if total_weight == 0 {
        return candidates.into_iter().next().cloned();
    }

    let random_value = random_u32() % total_weight;
    let mut acc = 0u32;

    for r in candidates {
        acc += r.weight as u32;
        if random_value < acc {
            return Some(r.clone());
        }
    }

    records.into_iter().next()
}

fn lookup_srv(host: &str, timeout: Duration) -> Result<Option<SrvRecord>, String> {
    let query_name = format!("_minecraft._tcp.{}", host.trim_end_matches('.'));
    let id = random_dns_id();
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0x0100u16.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    encode_dns_name(&query_name, &mut packet)?;
    packet.extend_from_slice(&33u16.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());

    let servers = nameservers();

    if servers.is_empty() {
        return Err("no DNS nameservers configured".to_string());
    }

    let mut last_error = String::new();

    for ip in servers {
        let server = SocketAddr::new(ip, 53);

        match query_dns_udp(server, &packet, timeout) {
            Ok(response) => match parse_srv_response(&response, id) {
                Ok(records) => {
                    if records.is_empty() {
                        return Ok(None);
                    }
                    return Ok(select_srv_record(records));
                }
                Err(err) => last_error = err,
            },
            Err(err) => last_error = err,
        }
    }

    Err(format!("SRV lookup failed: {}", last_error))
}

fn query_dns_udp(server: SocketAddr, packet: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
    let bind = if server.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(bind).map_err(|e| format!("UDP bind: {}", e))?;
    sock.connect(server).map_err(|e| format!("UDP connect: {}", e))?;

    sock.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    sock.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    sock.send(packet).map_err(|e| format!("DNS send: {}", e))?;

    let mut buf = vec![0u8; 4096];
    let n = sock.recv(&mut buf).map_err(|e| format!("DNS receive: {}", e))?;
    buf.truncate(n);
    Ok(buf)
}

fn parse_dns_name(data: &[u8], start: usize) -> Result<(String, usize), String> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = start;
    let mut end = start;
    let mut jumped = false;
    let mut hops = 0usize;

    loop {
        if pos >= data.len() {
            return Err("truncated DNS name".to_string());
        }

        let len = data[pos];

        if len == 0 {
            if !jumped {
                end = pos + 1;
            }
            break;
        }

        if len & 0xC0 == 0xC0 {
            if pos + 1 >= data.len() {
                return Err("truncated DNS pointer".to_string());
            }

            let offset = (((len & 0x3F) as usize) << 8) | data[pos + 1] as usize;

            if !jumped {
                end = pos + 2;
                jumped = true;
            }

            hops += 1;
            if hops > 16 {
                return Err("DNS name pointer loop".to_string());
            }

            pos = offset;
            continue;
        }

        if len & 0xC0 != 0 {
            return Err("invalid DNS label".to_string());
        }

        let len = len as usize;
        if pos + 1 + len > data.len() {
            return Err("truncated DNS label".to_string());
        }

        let label = std::str::from_utf8(&data[pos + 1..pos + 1 + len])
            .map_err(|_| "invalid UTF-8 in DNS name".to_string())?;
        labels.push(label.to_string());
        pos += 1 + len;

        if !jumped {
            end = pos;
        }
    }

    Ok((labels.join("."), end))
}

fn parse_srv_response(data: &[u8], expected_id: u16) -> Result<Vec<SrvRecord>, String> {
    if data.len() < 12 {
        return Err("DNS response too short".to_string());
    }

    let id = u16::from_be_bytes([data[0], data[1]]);
    if id != expected_id {
        return Err("DNS response ID mismatch".to_string());
    }

    let flags = u16::from_be_bytes([data[2], data[3]]);
    let rcode = flags & 0x000F;
    if rcode != 0 {
        return Err(format!("DNS server returned error code {}", rcode));
    }
    if flags & 0x0200 != 0 {
        return Err("DNS response truncated".to_string());
    }

    let qdcount = u16::from_be_bytes([data[4], data[5]]) as usize;
    let ancount = u16::from_be_bytes([data[6], data[7]]) as usize;
    let mut pos = 12;

    for _ in 0..qdcount {
        let (_, next) = parse_dns_name(data, pos)?;
        pos = next;
        if pos + 4 > data.len() {
            return Err("truncated DNS question".to_string());
        }
        pos += 4;
    }

    let mut records = Vec::new();

    for _ in 0..ancount {
        let (_, next) = parse_dns_name(data, pos)?;
        pos = next;
        if pos + 10 > data.len() {
            return Err("truncated DNS answer".to_string());
        }

        let rtype = u16::from_be_bytes([data[pos], data[pos + 1]]);
        let rdlength = u16::from_be_bytes([data[pos + 8], data[pos + 9]]) as usize;
        pos += 10;

        if pos + rdlength > data.len() {
            return Err("truncated DNS rdata".to_string());
        }

        if rtype == 33 && rdlength >= 7 {
            let priority = u16::from_be_bytes([data[pos], data[pos + 1]]);
            let weight = u16::from_be_bytes([data[pos + 2], data[pos + 3]]);
            let port = u16::from_be_bytes([data[pos + 4], data[pos + 5]]);

            let (target, next_pos) = parse_dns_name(data, pos + 6)?;
            if next_pos > pos + rdlength {
                return Err("invalid SRV record: target name extends beyond rdata".to_string());
            }

            let target = target.trim_end_matches('.').to_string();

            if !target.is_empty() {
                records.push(SrvRecord {
                    priority,
                    weight,
                    port,
                    target,
                });
            }
        }

        pos += rdlength;
    }

    Ok(records)
}

fn render(info: &StatusInfo) -> String {
    let mut out = String::new();

    if let Some(description) = &info.description {
        out.push_str(&strip_formatting(description));
        out.push('\n');
    }

    out.push_str("=\n");
    let _ = writeln!(out, "{}{}", pad_label("Type"), strip_formatting(info.edition));
    let _ = writeln!(
        out,
        "{}{}",
        pad_label("Software"),
        strip_formatting(info.software.as_deref().unwrap_or("Unknown"))
    );
    let _ = writeln!(
        out,
        "{}{}",
        pad_label("Version"),
        strip_formatting(info.version.as_deref().unwrap_or("Unknown"))
    );
    let _ = writeln!(
        out,
        "{}{}",
        pad_label("Protocol"),
        info.protocol
            .map(|v| v.to_string())
            .unwrap_or_else(|| "Unknown".to_string())
    );
    let _ = writeln!(
        out,
        "{}{}",
        pad_label("Players"),
        match (info.online, info.max) {
            (Some(online), Some(max)) => format!("{} / {}", online, max),
            (Some(online), None) => online.to_string(),
            _ => "Unknown".to_string(),
        }
    );

    if let Some(srv) = &info.srv {
        let _ = writeln!(
            out,
            "{}{}",
            pad_label("SRV"),
            format!(
                "{} -> {}:{} (priority {}, weight {})",
                strip_formatting(&srv.name),
                strip_formatting(&srv.target),
                srv.port,
                srv.priority,
                srv.weight
            )
        );
    }

    out.push_str("=\n");
    out.push_str("Online players:\n");

    if info.players.is_empty() {
        out.push_str("  None\n");
    } else {
        for (name, id) in &info.players {
            match id {
                Some(id) => {
                    let _ = writeln!(
                        out,
                        "  {} : {}",
                        strip_formatting(name),
                        strip_formatting(id)
                    );
                }
                None => {
                    let _ = writeln!(out, "  {}", strip_formatting(name));
                }
            }
        }
    }

    out
}

fn char_width(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn pad_label(label: &str) -> String {
    let width: usize = label.chars().map(char_width).sum();
    let spaces = 11usize.saturating_sub(width).max(1);
    format!("{}{}", label, " ".repeat(spaces))
}

fn tcp_connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {}", host, e))?
        .collect();

    if addrs.is_empty() {
        return Err(format!("no addresses found for {}", host));
    }

    let mut last = String::new();

    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(timeout));
                let _ = stream.set_write_timeout(Some(timeout));
                return Ok(stream);
            }
            Err(e) => last = e.to_string(),
        }
    }

    Err(format!("connect {}:{}: {}", host, port, last))
}

fn udp_connect(host: &str, port: u16, timeout: Duration) -> Result<UdpSocket, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {}", host, e))?
        .collect();

    if addrs.is_empty() {
        return Err(format!("no addresses found for {}", host));
    }

    let mut last = String::new();

    for addr in addrs {
        let bind = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };

        match UdpSocket::bind(bind) {
            Ok(sock) => {
                if let Err(e) = sock.connect(addr) {
                    last = e.to_string();
                    continue;
                }
                let _ = sock.set_read_timeout(Some(timeout));
                let _ = sock.set_write_timeout(Some(timeout));
                return Ok(sock);
            }
            Err(e) => last = e.to_string(),
        }
    }

    Err(format!("udp connect {}:{}: {}", host, port, last))
}

fn write_varint(buf: &mut Vec<u8>, val: i32) {
    let mut value = val as u32;
    loop {
        if value & !0x7f == 0 {
            buf.push(value as u8);
            return;
        }
        buf.push(((value & 0x7f) | 0x80) as u8);
        value >>= 7;
    }
}

fn read_varint<R: Read>(r: &mut R) -> Result<i32, String> {
    let mut result: u32 = 0;
    let mut position: u32 = 0;
    loop {
        let mut byte = [0u8; 1];
        r.read_exact(&mut byte).map_err(|e| format!("read: {}", e))?;
        let value = (byte[0] & 0x7f) as u32;
        if position == 28 && value > 0x0f {
            return Err("varint is too big".to_string());
        }
        result |= value << position;
        if byte[0] & 0x80 == 0 {
            break;
        }
        position += 7;
        if position >= 35 {
            return Err("varint is too big".to_string());
        }
    }
    Ok(result as i32)
}

fn write_string(buf: &mut Vec<u8>, val: &str) {
    write_varint(buf, val.len() as i32);
    buf.extend_from_slice(val.as_bytes());
}

fn read_string<R: Read>(r: &mut R) -> Result<Vec<u8>, String> {
    let length = read_varint(r)?;
    if length < 0 {
        return Err("string length is negative".to_string());
    }
    if length as u64 > RECEIVE_LIMIT {
        return Err("string length exceeds receive limit".to_string());
    }
    let mut data = vec![0u8; length as usize];
    r.read_exact(&mut data).map_err(|e| format!("read: {}", e))?;
    Ok(data)
}

fn write_packet<W: Write>(w: &mut W, payload: &[u8]) -> Result<(), String> {
    let mut packet = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut packet, payload.len() as i32);
    packet.extend_from_slice(payload);
    w.write_all(&packet).map_err(|e| format!("write: {}", e))?;
    w.flush().map_err(|e| format!("write: {}", e))
}

fn java_status(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    let mut stream = tcp_connect(host, port, timeout)?;

    let mut handshake = Vec::new();
    write_varint(&mut handshake, 0);
    write_varint(&mut handshake, PROTOCOL_VERSION);
    write_string(&mut handshake, host);
    handshake.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut handshake, 1);
    write_packet(&mut stream, &handshake)?;

    let mut request = Vec::new();
    write_varint(&mut request, 0);
    write_packet(&mut stream, &request)?;

    let mut limited = (&stream).take(RECEIVE_LIMIT);
    let _length = read_varint(&mut limited)?;
    let packet_type = read_varint(&mut limited)?;

    if packet_type != 0 {
        return Err(format!(
            "status: received unexpected packet type (expected=0x00, received=0x{:02X})",
            packet_type
        ));
    }

    let data = read_string(&mut limited)?;
    let body = String::from_utf8(data).map_err(|e| format!("status: invalid UTF-8: {}", e))?;
    parse_java_status(&body)
}

fn parse_java_status(body: &str) -> Result<StatusInfo, String> {
    let json = JsonParser::parse(body).map_err(|e| format!("status: invalid JSON: {}", e))?;
    let mut info = StatusInfo {
        edition: "Java",
        ..StatusInfo::default()
    };

    info.description = json
        .get("description")
        .and_then(|v| v.to_text())
        .map(|v| strip_formatting(&v));

    if let Some(version) = json.get("version") {
        if let Some(name) = version.get("name").and_then(|v| v.to_text()) {
            info.version = Some(strip_formatting(&name));
        }
        info.protocol = version.get("protocol").and_then(|v| v.as_i64());
    }

    if let Some(players) = json.get("players") {
        info.online = players.get("online").and_then(|v| v.as_i64());
        info.max = players.get("max").and_then(|v| v.as_i64());

        if let Some(sample) = players.get("sample").and_then(|v| v.as_array()) {
            for entry in sample {
                let name = entry
                    .get("name")
                    .and_then(|v| v.to_text())
                    .map(|v| strip_formatting(&v))
                    .unwrap_or_default();

                if name.is_empty() {
                    continue;
                }

                let id = entry.get("id").and_then(parse_player_id);
                info.players.push((name, id));
            }
        }
    }

    info.software = detect_software(&json, info.version.as_deref().unwrap_or(""));
    Ok(info)
}

fn parse_player_id(value: &Json) -> Option<String> {
    match value {
        Json::Str(s) => Some(s.clone()),
        Json::Arr(items) if items.len() == 4 => {
            let mut a: u64 = 0;
            let mut b: u64 = 0;

            for (i, item) in items.iter().enumerate() {
                let n = item.as_f64()? as u64;
                if n > 0xFF {
                    return None;
                }

                if i < 2 {
                    a |= n << ((i % 2) * 8);
                } else {
                    b |= n << ((i % 2) * 8);
                }
            }

            Some(format!("{:016x}{:016x}", a, b))
        }
        _ => None,
    }
}

fn detect_software(json: &Json, version_name: &str) -> Option<String> {
    let lower = version_name.to_lowercase();

    for (key, name) in [
        ("purpur", "Purpur"),
        ("paper", "Paper"),
        ("folia", "Folia"),
        ("spigot", "Spigot"),
        ("craftbukkit", "CraftBukkit"),
        ("bukkit", "Bukkit"),
        ("neoforge", "NeoForge"),
        ("forge", "Forge"),
        ("fabric", "Fabric"),
        ("quilt", "Quilt"),
        ("velocity", "Velocity"),
        ("waterfall", "Waterfall"),
        ("bungeecord", "BungeeCord"),
        ("vanilla", "Vanilla"),
    ] {
        if lower.contains(key) {
            return Some(name.to_string());
        }
    }

    if json.get("forgeData").is_some() {
        return Some("Forge".to_string());
    }

    if let Some(modinfo) = json.get("modinfo") {
        if let Some(kind) = modinfo.get("type").and_then(|v| v.as_str()) {
            if !kind.is_empty() {
                return Some(match kind {
                    "FML" | "FML2" => "Forge".to_string(),
                    other => {
                        let cleaned: String = other
                            .chars()
                            .filter(|c| c.is_ascii_graphic() || *c == ' ')
                            .take(64)
                            .collect();
                        if cleaned.is_empty() {
                            return None;
                        }
                        cleaned
                    }
                });
            }
        }
    }

    if version_name.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        return Some("Vanilla/Unknown".to_string());
    }

    None
}

fn legacy_status(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    let mut stream = tcp_connect(host, port, timeout)?;
    stream.write_all(&[0xFE, 0x01]).map_err(|e| format!("write: {}", e))?;

    let mut header = [0u8; 3];
    stream.read_exact(&mut header).map_err(|e| format!("read: {}", e))?;

    if header[0] != 0xFF {
        return Err(format!(
            "status: received unexpected packet type (expected=0xFF, received=0x{:02X})",
            header[0]
        ));
    }

    let length = u16::from_be_bytes([header[1], header[2]]) as usize;
    if length < 2 {
        return Err(format!(
            "status: received status response with no data (bytes={})",
            length
        ));
    }

    let mut raw = vec![0u8; length * 2];
    stream.read_exact(&mut raw).map_err(|e| format!("read: {}", e))?;

    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let text = String::from_utf16(&units).map_err(|e| format!("status: invalid UTF-16: {}", e))?;

    if units.first() == Some(&0x00A7) && units.get(1) == Some(&0x0031) {
        let split: Vec<&str> = text.split('\0').collect();

        if split.len() < 6 {
            return Err(format!(
                "status: not enough information received (expected=6, received={})",
                split.len()
            ));
        }

        let protocol = split[1].parse::<i64>().map_err(|e| format!("invalid protocol: {}", e))?;
        let online = split[4]
            .parse::<i64>()
            .map_err(|e| format!("invalid online players: {}", e))?;
        let max = split[5]
            .parse::<i64>()
            .map_err(|e| format!("invalid max players: {}", e))?;
        let version_name = strip_formatting(split[2]);

        return Ok(StatusInfo {
            edition: "Java",
            software: detect_software(&Json::Null, &version_name),
            description: Some(strip_formatting(split[3])),
            version: Some(version_name),
            protocol: Some(protocol),
            online: Some(online),
            max: Some(max),
            players: Vec::new(),
            srv: None,
        });
    }

    let split: Vec<&str> = text.split('\u{00A7}').collect();

    if split.len() < 3 {
        return Err(format!(
            "status: not enough information received (expected=3, received={})",
            split.len()
        ));
    }

    let online = split[1]
        .parse::<i64>()
        .map_err(|e| format!("invalid online players: {}", e))?;
    let max = split[2]
        .parse::<i64>()
        .map_err(|e| format!("invalid max players: {}", e))?;

    Ok(StatusInfo {
        edition: "Java",
        software: None,
        description: Some(strip_formatting(split[0])),
        version: None,
        protocol: None,
        online: Some(online),
        max: Some(max),
        players: Vec::new(),
        srv: None,
    })
}

fn bedrock_status(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    const MAGIC: [u8; 16] = [
        0x00, 0xFF, 0xFF, 0x00, 0xFE, 0xFE, 0xFE, 0xFE, 0xFD, 0xFD, 0xFD, 0xFD, 0x12, 0x34, 0x56, 0x78,
    ];

    let sock = udp_connect(host, port, timeout)?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut packet = Vec::with_capacity(33);
    packet.push(0x01);
    packet.extend_from_slice(&now_ms.to_be_bytes());
    packet.extend_from_slice(&MAGIC);
    packet.extend_from_slice(&0i64.to_be_bytes());
    sock.send(&packet).map_err(|e| format!("send: {}", e))?;

    let mut buf = vec![0u8; 65535];
    let n = sock.recv(&mut buf).map_err(|e| format!("receive: {}", e))?;
    let data = &buf[..n];

    if data.is_empty() {
        return Err("empty response".to_string());
    }

    if data[0] != 0x1C {
        return Err(format!(
            "statusbedrock: received unexpected packet type (expected=0x1C, received=0x{:02X})",
            data[0]
        ));
    }

    if data.len() < 35 {
        return Err("response too short".to_string());
    }

    if data[17..33] != MAGIC {
        return Err("invalid magic in response".to_string());
    }

    let strlen = u16::from_be_bytes([data[33], data[34]]) as usize;

    if data.len() < 35 + strlen {
        return Err("response truncated".to_string());
    }

    let server_id = String::from_utf8_lossy(&data[35..35 + strlen]).to_string();

    let mut motd = String::new();
    let mut protocol: Option<i64> = None;
    let mut version: Option<String> = None;
    let mut online: Option<i64> = None;
    let mut max: Option<i64> = None;

    for (k, value) in server_id.split(';').enumerate() {
        if value.trim().is_empty() {
            continue;
        }

        match k {
            1 => motd = value.to_string(),
            2 => {
                protocol = Some(
                    value
                        .parse::<i64>()
                        .map_err(|e| format!("invalid protocol: {}", e))?,
                )
            }
            3 => version = Some(value.to_string()),
            4 => {
                online = Some(
                    value
                        .parse::<i64>()
                        .map_err(|e| format!("invalid online players: {}", e))?,
                )
            }
            5 => {
                max = Some(
                    value
                        .parse::<i64>()
                        .map_err(|e| format!("invalid max players: {}", e))?,
                )
            }
            7 => {
                motd.push('\n');
                motd.push_str(value);
            }
            _ => {}
        }
    }

    let description = if motd.is_empty() {
        None
    } else {
        Some(strip_formatting(&motd))
    };

    Ok(StatusInfo {
        edition: "Bedrock",
        software: None,
        description,
        version,
        protocol,
        online,
        max,
        players: Vec::new(),
        srv: None,
    })
}

fn curl_capped(args: &[&str]) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("curl unavailable: {}", e))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "no stdout pipe".to_string())?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];

    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > MAX_CURL_OUTPUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("curl output exceeds limit".to_string());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("read curl output: {}", e));
            }
        }
    }

    let status = child.wait().map_err(|e| format!("wait curl: {}", e))?;

    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut err_pipe) = child.stderr.take() {
            let _ = err_pipe.read_to_string(&mut stderr);
        }
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            "request failed".to_string()
        } else {
            msg.to_string()
        });
    }

    String::from_utf8(buf).map_err(|_| "non-UTF8 response".to_string())
}

fn nethernet_status(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    let address = if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    };

    let max_time = timeout.as_secs().max(1).to_string();
    let mut errors = Vec::new();

    for scheme in ["https", "http"] {
        let url = format!("{}://{}/v1/join", scheme, address);

        match curl_capped(&[
            "-fsS",
            "--max-time",
            &max_time,
            "--max-filesize",
            "1048576",
            "-H",
            "Accept: application/json",
            &url,
        ]) {
            Ok(body) => match parse_nethernet_status(&body) {
                Ok(info) => return Ok(info),
                Err(err) => errors.push(format!("{}: {}", scheme, err)),
            },
            Err(err) => {
                if err.starts_with("curl unavailable") {
                    return Err(err);
                }
                errors.push(format!("{}: {}", scheme, err));
            }
        }
    }

    Err(errors.join("; "))
}

fn parse_nethernet_status(body: &str) -> Result<StatusInfo, String> {
    let json = JsonParser::parse(body)?;

    if !matches!(json, Json::Obj(_)) {
        return Err("response is not a JSON object".to_string());
    }

    if json.get("name").is_none() && json.get("version").is_none() && json.get("players").is_none() {
        return Err("response contains no status fields".to_string());
    }

    let name = json.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let level = json.get("level").and_then(|v| v.as_str()).unwrap_or("");
    let mut motd = String::new();

    if !name.trim().is_empty() {
        motd.push_str(name);
    }

    if !level.trim().is_empty() {
        if !motd.is_empty() {
            motd.push('\n');
        }
        motd.push_str(level);
    }

    Ok(StatusInfo {
        edition: "Bedrock",
        software: None,
        description: if motd.is_empty() {
            None
        } else {
            Some(strip_formatting(&motd))
        },
        version: json.get("version").and_then(|v| v.as_str()).map(|s| s.to_string()),
        protocol: json.get("protocol").and_then(|v| v.as_i64()),
        online: json.get("players").and_then(|v| v.as_i64()),
        max: json.get("maxPlayers").and_then(|v| v.as_i64()),
        players: Vec::new(),
        srv: None,
    })
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos + n > self.data.len() {
            return Err("unexpected end of response".to_string());
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        self.take(n).map(|_| ())
    }

    fn read_u16_le(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_nt(&mut self) -> Result<String, String> {
        let start = self.pos;

        while self.pos < self.data.len() && self.data[self.pos] != 0 {
            self.pos += 1;
        }

        if self.pos >= self.data.len() {
            return Err("unterminated string".to_string());
        }

        let bytes = &self.data[start..self.pos];
        self.pos += 1;
        Ok(bytes.iter().map(|&b| b as char).collect())
    }
}

fn query_handshake(sock: &UdpSocket, session: i32) -> Result<i32, String> {
    let mut req = vec![0xFE, 0xFD, 0x09];
    req.extend_from_slice(&(session & 0x0F0F0F0F).to_be_bytes());
    sock.send(&req).map_err(|e| format!("send: {}", e))?;

    let mut buf = vec![0u8; 65535];
    let n = sock.recv(&mut buf).map_err(|e| format!("receive: {}", e))?;
    let data = &buf[..n];

    if data.is_empty() || data[0] != 0x09 {
        let received = data.first().copied().unwrap_or(0);
        return Err(format!(
            "query: received unexpected packet type (expected=0x09, received=0x{:02X})",
            received
        ));
    }

    if data.len() < 5 {
        return Err("query: response too short".to_string());
    }

    let server_session = i32::from_be_bytes(data[1..5].try_into().unwrap());

    if server_session != session {
        return Err(format!(
            "query: session ID mismatch (expected={}, received={})",
            session, server_session
        ));
    }

    let mut cursor = Cursor { data, pos: 5 };
    let token = cursor.read_nt()?;
    token
        .parse::<i32>()
        .map_err(|e| format!("query: invalid challenge token: {}", e))
}

fn query_basic(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    let sock = udp_connect(host, port, timeout)?;
    let session = 0i32;
    let token = query_handshake(&sock, session)?;

    let mut req = vec![0xFE, 0xFD, 0x00];
    req.extend_from_slice(&(session & 0x0F0F0F0F).to_be_bytes());
    req.extend_from_slice(&token.to_be_bytes());
    sock.send(&req).map_err(|e| format!("send: {}", e))?;

    let mut buf = vec![0u8; 65535];
    let n = sock.recv(&mut buf).map_err(|e| format!("receive: {}", e))?;
    let data = &buf[..n];

    if data.is_empty() || data[0] != 0x00 {
        let received = data.first().copied().unwrap_or(0);
        return Err(format!(
            "query: received unexpected packet type (expected=0x00, received=0x{:02X})",
            received
        ));
    }

    if data.len() < 5 {
        return Err("query: response too short".to_string());
    }

    let server_session = i32::from_be_bytes(data[1..5].try_into().unwrap());

    if server_session != session {
        return Err(format!(
            "query: session ID mismatch (expected={}, received={})",
            session, server_session
        ));
    }

    let mut c = Cursor { data, pos: 5 };
    let motd = c.read_nt()?;
    let _game_type = c.read_nt()?;
    let _map = c.read_nt()?;
    let online = c
        .read_nt()?
        .parse::<i64>()
        .map_err(|e| format!("invalid online players: {}", e))?;
    let max = c
        .read_nt()?
        .parse::<i64>()
        .map_err(|e| format!("invalid max players: {}", e))?;
    let _host_port = c.read_u16_le()?;
    let _host_ip = c.read_nt()?;

    Ok(StatusInfo {
        edition: "Java",
        software: None,
        description: Some(strip_formatting(&motd)),
        version: None,
        protocol: None,
        online: Some(online),
        max: Some(max),
        players: Vec::new(),
        srv: None,
    })
}

fn query_full(host: &str, port: u16, timeout: Duration) -> Result<StatusInfo, String> {
    let sock = udp_connect(host, port, timeout)?;
    let session = 0i32;
    let token = query_handshake(&sock, session)?;

    let mut req = vec![0xFE, 0xFD, 0x00];
    req.extend_from_slice(&(session & 0x0F0F0F0F).to_be_bytes());
    req.extend_from_slice(&token.to_be_bytes());
    req.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    sock.send(&req).map_err(|e| format!("send: {}", e))?;

    let mut buf = vec![0u8; 65535];
    let n = sock.recv(&mut buf).map_err(|e| format!("receive: {}", e))?;
    let data = &buf[..n];

    if data.is_empty() || data[0] != 0x00 {
        let received = data.first().copied().unwrap_or(0);
        return Err(format!(
            "query: received unexpected packet type (expected=0x00, received=0x{:02X})",
            received
        ));
    }

    if data.len() < 5 {
        return Err("query: response too short".to_string());
    }

    let server_session = i32::from_be_bytes(data[1..5].try_into().unwrap());

    if server_session != session {
        return Err(format!(
            "query: session ID mismatch (expected={}, received={})",
            session, server_session
        ));
    }

    let mut c = Cursor { data, pos: 5 };
    c.skip(11)?;

    let mut pairs: Vec<(String, String)> = Vec::new();
    loop {
        let key = c.read_nt()?;
        if key.is_empty() {
            break;
        }
        let value = c.read_nt()?;
        pairs.push((key, value));
    }

    c.skip(10)?;

    let mut player_names: Vec<String> = Vec::new();
    loop {
        let name = c.read_nt()?;
        if name.is_empty() {
            break;
        }
        player_names.push(name);
    }

    let get = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    let description = get("hostname").map(|v| strip_formatting(&v));
    let version = get("version");
    let online = get("numplayers").and_then(|v| v.parse::<i64>().ok());
    let max = get("maxplayers").and_then(|v| v.parse::<i64>().ok());
    let players = player_names.into_iter().map(|name| (name, None)).collect();

    Ok(StatusInfo {
        edition: "Java",
        software: detect_software(&Json::Null, version.as_deref().unwrap_or("")),
        description,
        version,
        protocol: None,
        online,
        max,
        players,
        srv: None,
    })
}

fn remove_ansi_and_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        while let Some(&next) = chars.peek() {
                            chars.next();
                            if ('@'..='~').contains(&next) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(&next) = chars.peek() {
                            if next == '\x07' {
                                chars.next();
                                break;
                            }
                            if next == '\x1b' {
                                chars.next();
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                }
                                break;
                            }
                            chars.next();
                        }
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            '\n' | '\t' => out.push(c),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {}
            _ => out.push(c),
        }
    }

    out
}

fn strip_formatting(text: &str) -> String {
    let cleaned = remove_ansi_and_controls(text);
    let mut out = String::with_capacity(cleaned.len());
    let mut chars = cleaned.chars();

    while let Some(c) = chars.next() {
        if c == '\u{00A7}' {
            chars.next();
        } else {
            out.push(c);
        }
    }

    out
}

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool,
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(value) => Some(value),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(value) => Some(*value),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        self.as_f64().map(|value| value as i64)
    }

    fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(items) => Some(items),
            _ => None,
        }
    }

    fn to_text(&self) -> Option<String> {
        match self {
            Json::Str(value) => Some(value.clone()),
            Json::Num(value) => Some(format_number(*value)),
            Json::Obj(_) => {
                let mut out = String::new();

                if let Some(text) = self.get("text").and_then(|v| v.as_str()) {
                    out.push_str(text);
                }

                if let Some(extra) = self.get("extra").and_then(|v| v.as_array()) {
                    for child in extra {
                        if let Some(text) = child.to_text() {
                            out.push_str(&text);
                        }
                    }
                }

                Some(out)
            }
            Json::Arr(items) => {
                let mut out = String::new();

                for child in items {
                    if let Some(text) = child.to_text() {
                        out.push_str(&text);
                    }
                }

                Some(out)
            }
            _ => None,
        }
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        (value as i64).to_string()
    } else {
        value.to_string()
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(input: &'a str) -> Result<Json, String> {
        let mut parser = JsonParser {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        };
        parser.skip_whitespace();
        let value = parser.value()?;
        parser.skip_whitespace();

        if parser.pos != parser.bytes.len() {
            return Err("trailing data in JSON".to_string());
        }

        Ok(value)
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\n' | b'\r' | b'\t')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn value(&mut self) -> Result<Json, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting too deep".to_string());
        }

        self.skip_whitespace();
        let first = self
            .peek()
            .ok_or_else(|| "unexpected end of JSON".to_string())?;

        self.depth += 1;
        let result = match first {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(Json::Str),
            b't' => {
                self.literal("true")?;
                Ok(Json::Bool)
            }
            b'f' => {
                self.literal("false")?;
                Ok(Json::Bool)
            }
            b'n' => {
                self.literal("null")?;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("unexpected character in JSON: 0x{:02x}", c)),
        };
        self.depth -= 1;
        result
    }

    fn literal(&mut self, expected: &str) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(expected.as_bytes()) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err("invalid JSON literal".to_string())
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;

        if self.peek() == Some(b'-') {
            self.pos += 1;
        }

        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }

        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        let value: f64 = text.parse().map_err(|_| format!("invalid number: {:?}", text))?;
        Ok(Json::Num(value))
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".to_string());
        }

        self.pos += 1;
        let mut out = String::new();

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;

            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape".to_string())?;
                    self.pos += 1;

                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;

                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos) == Some(&b'\\')
                                    && self.bytes.get(self.pos + 1) == Some(&b'u')
                                {
                                    self.pos += 2;
                                    let low = self.hex4()?;

                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        let cp = 0x10000
                                            + (((code as u32 - 0xD800) << 10)
                                                | (low as u32 - 0xDC00));
                                        out.push(
                                            char::from_u32(cp).ok_or_else(|| {
                                                "invalid unicode escape".to_string()
                                            })?,
                                        );
                                    } else {
                                        return Err("invalid surrogate pair".to_string());
                                    }
                                } else {
                                    return Err("lone surrogate".to_string());
                                }
                            } else {
                                out.push(
                                    char::from_u32(code as u32)
                                        .ok_or_else(|| "invalid unicode escape".to_string())?,
                                );
                            }
                        }
                        other => return Err(format!("invalid escape: \\x{:02x}", other)),
                    }
                }
                _ => {
                    if b < 0x80 {
                        out.push(b as char);
                    } else {
                        let start = self.pos - 1;

                        while self.pos < self.bytes.len()
                            && (self.bytes[self.pos] & 0xC0) == 0x80
                        {
                            self.pos += 1;
                        }

                        let text = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|e| e.to_string())?;
                        out.push_str(text);
                    }
                }
            }
        }

        Err("unterminated string".to_string())
    }

    fn hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated unicode escape".to_string());
        }

        let text = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|e| e.to_string())?;
        let value = u16::from_str_radix(text, 16)
            .map_err(|_| format!("invalid unicode escape: {:?}", text))?;
        self.pos += 4;
        Ok(value)
    }

    fn object(&mut self) -> Result<Json, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_whitespace();

        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(entries));
        }

        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.skip_whitespace();

            if self.peek() != Some(b':') {
                return Err("expected ':' in JSON object".to_string());
            }

            self.pos += 1;
            let value = self.value()?;
            entries.push((key, value));
            self.skip_whitespace();

            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(entries));
                }
                _ => return Err("expected ',' or '}' in JSON object".to_string()),
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_whitespace();

        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }

        loop {
            let value = self.value()?;
            items.push(value);
            self.skip_whitespace();

            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err("expected ',' or ']' in JSON array".to_string()),
            }
        }
    }
}