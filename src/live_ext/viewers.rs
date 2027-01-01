use serde_json::Value;
use std::io::Read;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DOUYU_SECRET: &str = "r5*^5;}2#${XF[h+;'./.Q'1;,-]f'p[";

#[derive(Clone, Debug)]
pub struct ExtRankData {
    pub ranks: Vec<crate::live::AudienceRank>,
    pub groups: [Vec<crate::live::LiveRankGroup>; 2],
    pub online: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ViewerEvent {
    pub platform: String,
    pub room_id: String,
    pub value: Option<u64>,
    pub ranks: Option<ExtRankData>,
    pub rank_err: Option<String>,
}

pub struct LiveViewerHub {
    tx: Sender<(u64, String, String, Result<u64, String>)>,
    rx: Receiver<(u64, String, String, Result<u64, String>)>,
    gen: u64,
    rank_tx: Sender<(u64, String, String, Result<ExtRankData, String>)>,
    rank_rx: Receiver<(u64, String, String, Result<ExtRankData, String>)>,
    rank_gen: u64,
}

impl LiveViewerHub {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (rank_tx, rank_rx) = mpsc::channel();
        LiveViewerHub { tx, rx, gen: 0, rank_tx, rank_rx, rank_gen: 0 }
    }

    pub fn request(&mut self, platform: &str, room_id: &str, uid: &str) {
        if platform != "bilibili" && platform != "douyu" {
            return;
        }
        if room_id.trim().is_empty() {
            return;
        }
        if platform == "bilibili" && uid.trim().is_empty() {
            return;
        }
        self.gen = self.gen.wrapping_add(1);
        let gen = self.gen;
        let plat = platform.to_string();
        let rid = room_id.to_string();
        let uid = uid.to_string();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("live-viewers".into()).spawn(move || {
            let res = fetch_viewer_count(&plat, &rid, &uid);
            let _ = tx.send((gen, plat, rid, res));
        });
        if spawned.is_err() {
            let _ = self.tx.send((gen, platform.to_string(), room_id.to_string(), Err("人数请求线程启动失败".into())));
        }
    }

    pub fn request_ranks(&mut self, platform: &str, room_id: &str, uid: &str) {
        if platform != "bilibili" && platform != "douyu" {
            return;
        }
        if room_id.trim().is_empty() {
            return;
        }
        if platform == "bilibili" && uid.trim().is_empty() {
            return;
        }
        self.rank_gen = self.rank_gen.wrapping_add(1);
        let gen = self.rank_gen;
        let plat = platform.to_string();
        let rid = room_id.to_string();
        let uid = uid.to_string();
        let tx = self.rank_tx.clone();
        let spawned = std::thread::Builder::new().name("live-ranks".into()).spawn(move || {
            let res = fetch_ext_ranks(&plat, &rid, &uid);
            let _ = tx.send((gen, plat, rid, res));
        });
        if spawned.is_err() {
            let _ = self.rank_tx.send((gen, platform.to_string(), room_id.to_string(), Err("榜单请求线程启动失败".into())));
        }
    }

    pub fn cancel_ranks(&mut self) {
        self.rank_gen = self.rank_gen.wrapping_add(1);
    }

    pub fn poll(&mut self) -> Vec<ViewerEvent> {
        let mut events = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok((gen, platform, room_id, res)) => {
                    if gen != self.gen {
                        continue;
                    }
                    match res {
                        Ok(v) => {
                            crate::logln!("[live_viewers] platform={} room={} online={}", platform, room_id, v);
                            events.push(ViewerEvent { platform, room_id, value: Some(v), ranks: None, rank_err: None });
                        }
                        Err(e) => {
                            crate::logln!("[live_viewers] platform={} room={} err={}", platform, room_id, e.chars().take(80).collect::<String>());
                            events.push(ViewerEvent { platform, room_id, value: None, ranks: None, rank_err: None });
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        loop {
            match self.rank_rx.try_recv() {
                Ok((gen, platform, room_id, res)) => {
                    if gen != self.rank_gen {
                        continue;
                    }
                    match res {
                        Ok(data) => {
                            let rn = data.ranks.len();
                            let g0 = data.groups[0].iter().map(|g| g.count).sum::<u64>();
                            let g1 = data.groups[1].iter().map(|g| g.count).sum::<u64>();
                            crate::logln!("[live_ranks] platform={} room={} ranks={} g0={} g1={} online={:?}", platform, room_id, rn, g0, g1, data.online);
                            events.push(ViewerEvent { platform, room_id, value: data.online, ranks: Some(data), rank_err: None });
                        }
                        Err(e) => {
                            crate::logln!("[live_ranks] platform={} room={} err={}", platform, room_id, e.chars().take(80).collect::<String>());
                            events.push(ViewerEvent { platform, room_id, value: None, ranks: None, rank_err: Some(e) });
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        events
    }
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn rand_hex(n_bytes: usize) -> String {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    let mut buf = vec![0u8; n_bytes];
    let _ = rng.fill(&mut buf);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(n_bytes * 2);
    for b in buf {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn http_get_json(agent: &ureq::Agent, url: &str, referer: &str, ua: &str) -> Result<Value, String> {
    let resp = match agent.get(url).set("User-Agent", ua).set("Referer", referer).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP {}", code)),
        Err(_) => return Err("网络异常".into()),
    };
    let body = resp.into_string().map_err(|_| "响应解析失败".to_string())?;
    serde_json::from_str(&body).map_err(|_| "JSON解析失败".to_string())
}

fn fetch_viewer_count(platform: &str, room_id: &str, uid: &str) -> Result<u64, String> {
    match platform {
        "bilibili" => fetch_bilibili_viewers(room_id, uid),
        "douyu" => fetch_douyu_vip(room_id),
        _ => Err("未接入人数来源".into()),
    }
}

fn fetch_ext_ranks(platform: &str, room_id: &str, uid: &str) -> Result<ExtRankData, String> {
    match platform {
        "bilibili" => fetch_bilibili_ranks(room_id, uid),
        "douyu" => fetch_douyu_ranks(room_id),
        _ => Err("未接入榜单来源".into()),
    }
}

fn json_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn json_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().filter(|x| x.is_finite() && *x >= 0.0).map(|x| x as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn fetch_bilibili_ranks(room_id: &str, uid: &str) -> Result<ExtRankData, String> {
    if uid.trim().is_empty() {
        return Err("缺少主播uid".into());
    }
    let url = format!(
        "https://api.live.bilibili.com/xlive/general-interface/v1/rank/getOnlineGoldRank?ruid={}&roomId={}&page=1&pageSize=50",
        uid.trim(),
        room_id.trim()
    );
    let agent = crate::live_ext::bilibili::http_agent();
    let v = http_get_json(&agent, &url, crate::live_ext::bilibili::LIVE_REFERER, crate::live_ext::bilibili::WEB_UA)?;
    parse_bilibili_rank_value(&v)
}

fn parse_bilibili_rank_value(v: &Value) -> Result<ExtRankData, String> {
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(format!("接口返回 code={}", code));
    }
    let online = v
        .pointer("/data/onlineNum")
        .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.trim().parse::<u64>().ok())));
    let items = v
        .pointer("/data/OnlineRankItem")
        .and_then(|x| x.as_array())
        .or_else(|| v.pointer("/data/rankList").and_then(|x| x.as_array()));
    let mut ranks: Vec<crate::live::AudienceRank> = Vec::new();
    if let Some(arr) = items {
        for (i, it) in arr.iter().enumerate() {
            let nickname = json_text(it.get("name"));
            if nickname.is_empty() {
                continue;
            }
            let rank = match json_u64(it.get("userRank")) {
                0 => (i as u64) + 1,
                n => n,
            };
            let face = json_text(it.get("face"));
            let avatar = crate::live_ext::bilibili::normalize_image_url(&face);
            let wealth = json_u64(it.get("wealth_level")) as u32;
            let guard = json_u64(it.get("guard_level")) as u32;
            let level = if wealth > 0 { wealth } else { guard };
            let score = json_u64(it.get("score"));
            ranks.push(crate::live::AudienceRank {
                rank,
                uid: json_text(it.get("uid")),
                nickname,
                avatar,
                level,
                score,
            });
        }
    }
    ranks.sort_by_key(|r| r.rank);
    ranks.truncate(50);
    let contrib = if ranks.is_empty() {
        Vec::new()
    } else {
        vec![crate::live::LiveRankGroup {
            desc: "高能榜".to_string(),
            count: ranks.len() as u64,
            online: true,
            seats: ranks.clone(),
        }]
    };
    let mut high_sorted = ranks.clone();
    high_sorted.sort_by(|a, b| b.level.cmp(&a.level).then(b.score.cmp(&a.score)).then(a.rank.cmp(&b.rank)));
    let high = if high_sorted.is_empty() {
        Vec::new()
    } else {
        vec![crate::live::LiveRankGroup {
            desc: "荣耀等级".to_string(),
            count: high_sorted.len() as u64,
            online: true,
            seats: high_sorted,
        }]
    };
    Ok(ExtRankData { ranks, groups: [contrib, high], online })
}

pub fn fetch_bilibili_viewers(room_id: &str, uid: &str) -> Result<u64, String> {
    if uid.trim().is_empty() {
        return Err("缺少主播uid".into());
    }
    let url = format!(
        "https://api.live.bilibili.com/xlive/general-interface/v1/rank/getOnlineGoldRank?ruid={}&roomId={}&page=1&pageSize=1",
        uid.trim(),
        room_id.trim()
    );
    let agent = crate::live_ext::bilibili::http_agent();
    let v = http_get_json(&agent, &url, crate::live_ext::bilibili::LIVE_REFERER, crate::live_ext::bilibili::WEB_UA)?;
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(format!("接口返回 code={}", code));
    }
    let num = v.pointer("/data/onlineNum").and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.trim().parse::<u64>().ok())));
    match num {
        Some(n) => Ok(n),
        None => Err("缺少onlineNum".into()),
    }
}

pub(crate) fn parse_bili_packets(bytes: &[u8], out: &mut Vec<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    let mut off = 0usize;
    while off + 16 <= bytes.len() {
        let total = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
        let hl = u16::from_be_bytes([bytes[off + 4], bytes[off + 5]]) as usize;
        let proto = u16::from_be_bytes([bytes[off + 6], bytes[off + 7]]);
        let op = u32::from_be_bytes([bytes[off + 8], bytes[off + 9], bytes[off + 10], bytes[off + 11]]);
        if total < 16 || hl < 16 || hl > total || off + total > bytes.len() {
            break;
        }
        let body = &bytes[off + hl..off + total];
        if op == 5 {
            if proto == 2 {
                let mut d = flate2::read::ZlibDecoder::new(body);
                let mut decoded = Vec::new();
                if d.read_to_end(&mut decoded).is_ok() {
                    parse_bili_packets(&decoded, out, depth + 1);
                }
            } else if proto == 0 || proto == 1 {
                out.push(String::from_utf8_lossy(body).to_string());
            }
        }
        off += total;
    }
}

struct DouyuEnc {
    rand_str: String,
    enc_time: u32,
    heartbeat_key: String,
    heartbeat_key_ver: String,
    danmu_key: String,
}

fn douyu_enc(rid: &str, devid: &str) -> Result<DouyuEnc, String> {
    let url = format!("https://www.douyu.com/wgapi/livenc/liveweb/websec/getEncryption?did={}", devid);
    let agent = crate::live_ext::bilibili::http_agent();
    let resp = match agent
        .get(&url)
        .set("User-Agent", crate::live_ext::douyu::WEB_UA)
        .set("Referer", &format!("https://www.douyu.com/{}", rid))
        .set("Cookie", &format!("dy_did={}", devid))
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("getEncryption HTTP {}", code)),
        Err(_) => return Err("getEncryption 网络异常".into()),
    };
    let body = resp.into_string().map_err(|_| "getEncryption 响应解析失败".to_string())?;
    let v: Value = serde_json::from_str(&body).map_err(|_| "getEncryption JSON解析失败".to_string())?;
    let err = v.get("error").and_then(|x| x.as_i64()).unwrap_or(-1);
    if err != 0 {
        return Err(format!("getEncryption error={}", err));
    }
    let d = v.get("data").ok_or_else(|| "getEncryption缺少data".to_string())?;
    let key = d.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let rand_str = d.get("rand_str").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let enc_time = d.get("enc_time").and_then(|x| x.as_u64()).unwrap_or(1) as u32;
    let hb_key = d.pointer("/cpp/heartbeat/key").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let hb_ver = d.pointer("/cpp/heartbeat/key_ver").and_then(|x| x.as_str()).unwrap_or("1.1").to_string();
    let dm_key = d.pointer("/cpp/danmu/key").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if key.is_empty() || rand_str.is_empty() || hb_key.is_empty() || dm_key.is_empty() {
        return Err("getEncryption字段缺失".into());
    }
    Ok(DouyuEnc { rand_str, enc_time, heartbeat_key: hb_key, heartbeat_key_ver: hb_ver, danmu_key: dm_key })
}

fn md5_iter_sign(seed: &str, key: &str, enc_time: u32, o: &str) -> String {
    let mut f = seed.to_string();
    for _ in 0..enc_time {
        f = crate::live_ext::douyu::md5_hex(&format!("{}{}", f, key));
    }
    crate::live_ext::douyu::md5_hex(&format!("{}{}{}", f, key, o))
}

fn douyu_stt(payload: &str) -> Vec<u8> {
    let p = payload.as_bytes();
    let total = (8 + p.len() + 1) as u32;
    let mut out = Vec::with_capacity(12 + p.len() + 1);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&0x2b1u32.to_le_bytes());
    out.extend_from_slice(p);
    out.push(0);
    out
}

fn douyu_field_after(s: &str, anchor: &str, field: &str) -> Option<String> {
    let i = s.find(anchor)?;
    let rest = &s[i + anchor.len()..];
    let j = rest.find(field)?;
    let v = &rest[j + field.len()..];
    let end = v.find('/').unwrap_or(v.len());
    let t = &v[..end];
    if t.is_empty() { None } else { Some(t.to_string()) }
}

fn run_douyu_port(rid: &str, port: u16) -> Result<u64, String> {
    let devid = format!("{}00061701", rand_hex(12));
    let ws = DouyuWs::connect("wsproxy.douyu.com", port)?;
    let rt = now_unix();
    let vk = crate::live_ext::douyu::md5_hex(&format!("{}{}{}", rt, DOUYU_SECRET, devid));
    let login = format!(
        "type@=loginreq/roomid@={}/dfl@=/username@=/password@=/ltkid@=/biz@=/stk@=/devid@={}/ct@=0/pt@=2/cvr@=0/tvr@=7/apd@=/jwt@=/rt@={}/vk@={}/ver@=20220825/aver@=218101901/dmbt@=edge/dmbv@=159/",
        rid, devid, rt, vk
    );
    let login_pkt = douyu_stt(&login);
    ws.send(&login_pkt)?;
    let agent = crate::live_ext::bilibili::http_agent();
    let play = crate::live_ext::douyu::fetch_play_info(&agent, None, rid, 4).map_err(|e| format!("斗鱼取流失败: {}", e))?;
    let raw_surl = play.urls.first().cloned().unwrap_or_default();
    if raw_surl.is_empty() {
        return Err("斗鱼取流地址为空".into());
    }
    let enc_surl = raw_surl.replace('@', "@A").replace('/', "@S");
    let enc = douyu_enc(rid, &devid)?;
    let ext = r#"{"bt":0,"ex":"","is_ma":0,"isp":"","is_mix":0,"definition":"2K60","vbr":0,"cs":0}"#;
    let ssr = format!(
        "type@=ssr/uid@=0/rid@={}/ec@=0/surl@={}/cdn@=hw-h5/isp2p@=0/did@=/ps@=1/ct@=0/pt@=2/ext@={}/pid@=41281798656216883/uip@=/v_type@=0/aver@=Douyu_new/",
        rid, enc_surl, ext
    );
    ws.send(&douyu_stt(&ssr))?;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(9);
    let mut acc = String::new();
    let mut stage = 0u8;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("斗鱼贵宾数获取超时 stage={}", stage));
        }
        match ws.recv() {
            DouyuRecv::Data(data) => {
                let chunk = String::from_utf8_lossy(&data);
                acc.push_str(&chunk);
                if acc.len() > 256 * 1024 {
                    let cut = acc.len() - 128 * 1024;
                    acc.drain(..cut);
                }
                if stage == 0 && acc.contains("type@=loginres") {
                    std::thread::sleep(Duration::from_millis(800));
                    let ts = now_unix() + 1;
                    let sig = md5_iter_sign(&enc.rand_str, &enc.heartbeat_key, enc.enc_time, &format!("{}{}{}", rid, devid, ts));
                    let keep = format!(
                        "type@=keeplive/vbw@=0/cdn@=/tick@={}/kd@=/alg_ver@=1.0/key_ver@={}/sig@={}/",
                        ts, enc.heartbeat_key_ver, sig
                    );
                    ws.send(&douyu_stt("type@=livreq/alg_ver@=1.0/key_ver@=1.0/"))?;
                    ws.send(&douyu_stt(&keep))?;
                    stage = 1;
                }
                if stage == 1 && acc.contains("type@=livres") {
                    if let Some(nonce) = douyu_field_after(&acc, "type@=livres", "nonce@=") {
                        let ts = now_unix() + 1;
                        let sig = crate::live_ext::douyu::md5_hex(&format!("{}{}{}{}{}", nonce, enc.danmu_key, rid, devid, ts));
                        let req = format!("type@=lsigreq/sig@={}/ts@={}/", sig, ts);
                        ws.send(&douyu_stt(&req))?;
                        std::thread::sleep(Duration::from_millis(120));
                        ws.send(&douyu_stt("type@=get/msgtype@=oni/"))?;
                        ws.send(&douyu_stt("type@=qtlnq/"))?;
                        stage = 2;
                        acc.clear();
                    }
                }
                if stage == 2 && acc.contains("type@=oni") {
                    if let Some(vn) = douyu_field_after(&acc, "type@=oni", "vn@=") {
                        if let Ok(n) = vn.trim().parse::<u64>() {
                            if n > 0 {
                                return Ok(n);
                            }
                        }
                    }
                }
                if acc.contains("type@=error") {
                    return Err(format!("斗鱼贵宾数错误 stage={}", stage));
                }
            }
            DouyuRecv::Closed => return Err("斗鱼连接关闭".into()),
            DouyuRecv::Timeout => {}
            DouyuRecv::Err(rc) => return Err(format!("斗鱼读取失败 rc={}", rc)),
        }
    }
}

pub(crate) enum DouyuRecv {
    Data(Vec<u8>),
    Timeout,
    Closed,
    Err(u32),
}

fn douyu_payload_slice<'a>(acc: &'a str, typ: &str) -> Option<&'a str> {
    let pat = format!("type@={}", typ);
    let i = acc.find(&pat)?;
    let s = &acc[i..];
    let end = s.find('\0').unwrap_or(s.len());
    Some(&s[..end])
}

fn douyu_payload_field<'a>(payload: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{}@=", key);
    for part in payload.split('/') {
        if let Some(v) = part.strip_prefix(&prefix) {
            return Some(v);
        }
    }
    None
}

fn douyu_decode_records(raw: &str) -> Vec<Vec<(String, String)>> {
    let pass = raw.replace("@A", "@").replace("@S", "/");
    let mut out: Vec<Vec<(String, String)>> = Vec::new();
    for rec in pass.split("//") {
        if rec.trim().is_empty() {
            continue;
        }
        let mut fields: Vec<(String, String)> = Vec::new();
        for part in rec.split('/') {
            if part.is_empty() {
                continue;
            }
            let Some((k, v)) = part.split_once("@A=") else { continue };
            let val = v.replace("@A", "@").replace("@S", "/");
            fields.push((k.to_string(), val));
        }
        if !fields.is_empty() {
            out.push(fields);
        }
    }
    out
}

fn douyu_rec_field<'a>(rec: &'a [(String, String)], key: &str) -> &'a str {
    rec.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("")
}

fn douyu_rec_u64(rec: &[(String, String)], key: &str) -> u64 {
    douyu_rec_field(rec, key).trim().parse::<u64>().unwrap_or(0)
}

fn douyu_avatar(icon: &str) -> String {
    let icon = icon.trim();
    if icon.is_empty() {
        return String::new();
    }
    if icon.starts_with("http://") || icon.starts_with("https://") || icon.starts_with("//") {
        crate::live_ext::douyu::normalize_image_url(icon)
    } else {
        crate::live_ext::douyu::normalize_image_url(&format!("https://apic.douyucdn.cn/upload/{}_big.jpg", icon))
    }
}

fn parse_douyu_oul(raw: &str) -> Vec<crate::live::AudienceRank> {
    let mut out: Vec<crate::live::AudienceRank> = Vec::new();
    for rec in douyu_decode_records(raw) {
        let nickname = douyu_rec_field(&rec, "nn").trim().to_string();
        if nickname.is_empty() {
            continue;
        }
        let rk = douyu_rec_u64(&rec, "rk");
        let rank = if rk > 0 { rk } else { out.len() as u64 + 1 };
        out.push(crate::live::AudienceRank {
            rank,
            uid: douyu_rec_field(&rec, "uid").trim().to_string(),
            nickname,
            avatar: douyu_avatar(douyu_rec_field(&rec, "icon")),
            level: douyu_rec_u64(&rec, "lv").min(u32::MAX as u64) as u32,
            score: douyu_rec_u64(&rec, "pt"),
        });
        if out.len() >= 100 {
            break;
        }
    }
    out
}

fn parse_douyu_dayrk(raw: &str) -> Vec<crate::live::AudienceRank> {
    let mut out: Vec<crate::live::AudienceRank> = Vec::new();
    for rec in douyu_decode_records(raw) {
        let nickname = douyu_rec_field(&rec, "nickname").trim().to_string();
        if nickname.is_empty() {
            continue;
        }
        let crk = douyu_rec_u64(&rec, "crk");
        let rank = if crk > 0 { crk } else { out.len() as u64 + 1 };
        out.push(crate::live::AudienceRank {
            rank,
            uid: douyu_rec_field(&rec, "uid").trim().to_string(),
            nickname,
            avatar: douyu_avatar(douyu_rec_field(&rec, "icon")),
            level: douyu_rec_u64(&rec, "level").min(u32::MAX as u64) as u32,
            score: douyu_rec_u64(&rec, "gold"),
        });
        if out.len() >= 100 {
            break;
        }
    }
    out
}

fn parse_douyu_ovl(raw: &str, vn: u64) -> Vec<crate::live::LiveRankGroup> {
    let mut seats: Vec<crate::live::AudienceRank> = Vec::new();
    for rec in douyu_decode_records(raw) {
        let nickname = douyu_rec_field(&rec, "nn").trim().to_string();
        if nickname.is_empty() {
            continue;
        }
        let rk = douyu_rec_u64(&rec, "rk");
        let rank = if rk > 0 { rk } else { seats.len() as u64 + 1 };
        seats.push(crate::live::AudienceRank {
            rank,
            uid: douyu_rec_field(&rec, "uid").trim().to_string(),
            nickname,
            avatar: douyu_avatar(douyu_rec_field(&rec, "icon")),
            level: douyu_rec_u64(&rec, "lv").min(u32::MAX as u64) as u32,
            score: 0,
        });
        if seats.len() >= 100 {
            break;
        }
    }
    if seats.is_empty() {
        return Vec::new();
    }
    let count = if vn > 0 { vn } else { seats.len() as u64 };
    vec![crate::live::LiveRankGroup { desc: "贵宾".to_string(), count, online: true, seats }]
}

fn build_douyu_rank_data(
    ranks: Vec<crate::live::AudienceRank>,
    dayrk: Vec<crate::live::AudienceRank>,
    groups2: Vec<crate::live::LiveRankGroup>,
) -> ExtRankData {
    let g0 = if dayrk.is_empty() {
        Vec::new()
    } else {
        vec![crate::live::LiveRankGroup {
            desc: "贡献榜".to_string(),
            count: dayrk.len() as u64,
            online: true,
            seats: dayrk,
        }]
    };
    ExtRankData { ranks, groups: [g0, groups2], online: None }
}

fn run_douyu_rank_port(rid: &str, port: u16) -> Result<ExtRankData, String> {
    let devid = format!("{}00061701", rand_hex(12));
    let ws = DouyuWs::connect("wsproxy.douyu.com", port)?;
    let rt = now_unix();
    let vk = crate::live_ext::douyu::md5_hex(&format!("{}{}{}", rt, DOUYU_SECRET, devid));
    let login = format!(
        "type@=loginreq/roomid@={}/dfl@=/username@=/password@=/ltkid@=/biz@=/stk@=/devid@={}/ct@=0/pt@=2/cvr@=0/tvr@=7/apd@=/jwt@=/rt@={}/vk@={}/ver@=20220825/aver@=218101901/dmbt@=edge/dmbv@=159/",
        rid, devid, rt, vk
    );
    ws.send(&douyu_stt(&login))?;
    let agent = crate::live_ext::bilibili::http_agent();
    let play = crate::live_ext::douyu::fetch_play_info(&agent, None, rid, 4).map_err(|e| format!("斗鱼取流失败: {}", e))?;
    let raw_surl = play.urls.first().cloned().unwrap_or_default();
    if raw_surl.is_empty() {
        return Err("斗鱼取流地址为空".into());
    }
    let enc_surl = raw_surl.replace('@', "@A").replace('/', "@S");
    let enc = douyu_enc(rid, &devid)?;
    let ext = r#"{"bt":0,"ex":"","is_ma":0,"isp":"","is_mix":0,"definition":"2K60","vbr":0,"cs":0}"#;
    let ssr = format!(
        "type@=ssr/uid@=0/rid@={}/ec@=0/surl@={}/cdn@=hw-h5/isp2p@=0/did@=/ps@=1/ct@=0/pt@=2/ext@={}/pid@=41281798656216883/uip@=/v_type@=0/aver@=Douyu_new/",
        rid, enc_surl, ext
    );
    ws.send(&douyu_stt(&ssr))?;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(9);
    let mut acc = String::new();
    let mut stage = 0u8;
    let mut oul: Option<Vec<crate::live::AudienceRank>> = None;
    let mut dayrk: Option<Vec<crate::live::AudienceRank>> = None;
    let mut ovl: Option<Vec<crate::live::LiveRankGroup>> = None;
    loop {
        if Instant::now() >= deadline {
            if let Some(ranks) = oul {
                return Ok(build_douyu_rank_data(ranks, dayrk.unwrap_or_default(), ovl.unwrap_or_default()));
            }
            return Err(format!("斗鱼榜单获取超时 stage={}", stage));
        }
        match ws.recv() {
            DouyuRecv::Data(data) => {
                let chunk = String::from_utf8_lossy(&data);
                acc.push_str(&chunk);
                if acc.len() > 512 * 1024 {
                    let cut = acc.len() - 256 * 1024;
                    acc.drain(..cut);
                }
                if stage == 0 && acc.contains("type@=loginres") {
                    std::thread::sleep(Duration::from_millis(800));
                    let ts = now_unix() + 1;
                    let sig = md5_iter_sign(&enc.rand_str, &enc.heartbeat_key, enc.enc_time, &format!("{}{}{}", rid, devid, ts));
                    let keep = format!(
                        "type@=keeplive/vbw@=0/cdn@=/tick@={}/kd@=/alg_ver@=1.0/key_ver@={}/sig@={}/",
                        ts, enc.heartbeat_key_ver, sig
                    );
                    ws.send(&douyu_stt("type@=livreq/alg_ver@=1.0/key_ver@=1.0/"))?;
                    ws.send(&douyu_stt(&keep))?;
                    stage = 1;
                }
                if stage == 1 && acc.contains("type@=livres") {
                    if let Some(nonce) = douyu_field_after(&acc, "type@=livres", "nonce@=") {
                        let ts = now_unix() + 1;
                        let sig = crate::live_ext::douyu::md5_hex(&format!("{}{}{}{}{}", nonce, enc.danmu_key, rid, devid, ts));
                        let req = format!("type@=lsigreq/sig@={}/ts@={}/", sig, ts);
                        ws.send(&douyu_stt(&req))?;
                        std::thread::sleep(Duration::from_millis(120));
                        ws.send(&douyu_stt("type@=get/msgtype@=oni/"))?;
                        ws.send(&douyu_stt("type@=get/msgtype@=oul/"))?;
                        ws.send(&douyu_stt("type@=get/msgtype@=dayrk/"))?;
                        ws.send(&douyu_stt("type@=get/msgtype@=ovl/"))?;
                        stage = 2;
                        acc.clear();
                    }
                }
                if stage == 2 {
                    if acc.contains("type@=error") {
                        return Err("斗鱼榜单请求错误".into());
                    }
                    if oul.is_none() {
                        if let Some(p) = douyu_payload_slice(&acc, "oul") {
                            let raw = douyu_payload_field(p, "ul").unwrap_or("");
                            oul = Some(parse_douyu_oul(raw));
                        }
                    }
                    if dayrk.is_none() {
                        if let Some(p) = douyu_payload_slice(&acc, "dayrk") {
                            let raw = douyu_payload_field(p, "list").unwrap_or("");
                            dayrk = Some(parse_douyu_dayrk(raw));
                        }
                    }
                    if ovl.is_none() {
                        if let Some(p) = douyu_payload_slice(&acc, "ovl") {
                            let vn = douyu_payload_field(p, "vn").and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
                            let raw = douyu_payload_field(p, "nl").unwrap_or("");
                            ovl = Some(parse_douyu_ovl(raw, vn));
                        }
                    }
                    if oul.is_some() && dayrk.is_some() && ovl.is_some() {
                        return Ok(build_douyu_rank_data(oul.unwrap_or_default(), dayrk.unwrap_or_default(), ovl.unwrap_or_default()));
                    }
                }
            }
            DouyuRecv::Closed => return Err("斗鱼连接关闭".into()),
            DouyuRecv::Timeout => {}
            DouyuRecv::Err(rc) => return Err(format!("斗鱼读取失败 rc={}", rc)),
        }
    }
}

pub fn fetch_douyu_ranks(rid: &str) -> Result<ExtRankData, String> {
    let rid = rid.trim();
    if rid.is_empty() || !rid.chars().all(|c| c.is_ascii_digit()) {
        return Err("房间号无效".into());
    }
    let mut last = String::new();
    for port in [6672u16, 6673, 6674, 6671] {
        match run_douyu_rank_port(rid, port) {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if last.contains("超时") || last.contains("关闭") {
                    break;
                }
            }
        }
    }
    Err(last)
}

pub(crate) struct DouyuWs {
    ws: *mut core::ffi::c_void,
    req: *mut core::ffi::c_void,
    conn: *mut core::ffi::c_void,
    session: *mut core::ffi::c_void,
}

unsafe impl Send for DouyuWs {}

impl Drop for DouyuWs {
    fn drop(&mut self) {
        use windows::Win32::Networking::WinHttp::*;
        unsafe {
            if !self.ws.is_null() {
                let _ = WinHttpCloseHandle(self.ws as *mut core::ffi::c_void);
            }
            if !self.req.is_null() {
                let _ = WinHttpCloseHandle(self.req as *mut core::ffi::c_void);
            }
            if !self.conn.is_null() {
                let _ = WinHttpCloseHandle(self.conn as *mut core::ffi::c_void);
            }
            if !self.session.is_null() {
                let _ = WinHttpCloseHandle(self.session as *mut core::ffi::c_void);
            }
        }
    }
}

impl DouyuWs {
    fn connect(host: &str, port: u16) -> Result<DouyuWs, String> {
        let hdr = format!("Origin: https://www.douyu.com\r\nUser-Agent: {}\r\n", crate::live_ext::douyu::WEB_UA);
        Self::connect_with(host, port, "/", &hdr, 350)
    }

    pub(crate) fn connect_danmu(host: &str, port: u16) -> Result<DouyuWs, String> {
        let hdr = format!("Origin: https://www.douyu.com\r\nUser-Agent: {}\r\n", crate::live_ext::douyu::WEB_UA);
        Self::connect_with(host, port, "/", &hdr, 200)
    }

    fn connect_with(host: &str, port: u16, path: &str, hdr: &str, recv_timeout_ms: i32) -> Result<DouyuWs, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Networking::WinHttp::*;
        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        unsafe {
            let agent = wide("RustreelLiveViewers");
            let session = WinHttpOpen(PCWSTR::from_raw(agent.as_ptr()), WINHTTP_ACCESS_TYPE_NO_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
            if session.is_null() {
                return Err("WinHttpOpen失败".into());
            }
            let _ = WinHttpSetTimeouts(session, 4000, 4000, 4000, 5000);
            let host_w = wide(host);
            let conn = WinHttpConnect(session, PCWSTR::from_raw(host_w.as_ptr()), port, 0);
            if conn.is_null() {
                let _ = WinHttpCloseHandle(session as *mut core::ffi::c_void);
                return Err("WinHttpConnect失败".into());
            }
            let verb = wide("GET");
            let path_w = wide(path);
            let req = WinHttpOpenRequest(conn, PCWSTR::from_raw(verb.as_ptr()), PCWSTR::from_raw(path_w.as_ptr()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE);
            if req.is_null() {
                let _ = WinHttpCloseHandle(conn as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(session as *mut core::ffi::c_void);
                return Err("WinHttpOpenRequest失败".into());
            }
            if WinHttpSetOption(Some(req as *const core::ffi::c_void), WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, None).is_err() {
                let _ = WinHttpCloseHandle(req as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(conn as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(session as *mut core::ffi::c_void);
                return Err("WebSocket升级选项失败".into());
            }
            let hdr_w: Vec<u16> = hdr.encode_utf16().collect();
            if WinHttpSendRequest(req, Some(&hdr_w), None, 0, 0, 0).is_err() || WinHttpReceiveResponse(req, std::ptr::null_mut()).is_err() {
                let _ = WinHttpCloseHandle(req as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(conn as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(session as *mut core::ffi::c_void);
                return Err("斗鱼WebSocket握手失败".into());
            }
            let ws = WinHttpWebSocketCompleteUpgrade(req as *const core::ffi::c_void, 0);
            if ws.is_null() {
                let _ = WinHttpCloseHandle(req as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(conn as *mut core::ffi::c_void);
                let _ = WinHttpCloseHandle(session as *mut core::ffi::c_void);
                return Err("斗鱼WebSocket升级失败".into());
            }
            let _ = WinHttpSetTimeouts(session, 4000, 4000, 4000, recv_timeout_ms);
            Ok(DouyuWs { ws, req, conn, session })
        }
    }

    pub(crate) fn send(&self, payload: &[u8]) -> Result<(), String> {
        use windows::Win32::Networking::WinHttp::*;
        let rc = unsafe { WinHttpWebSocketSend(self.ws as *mut core::ffi::c_void, WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE, Some(payload)) };
        if rc != 0 {
            return Err(format!("斗鱼发送失败 rc={}", rc));
        }
        Ok(())
    }

    pub(crate) fn recv(&self) -> DouyuRecv {
        use windows::Win32::Networking::WinHttp::*;
        let mut buf = vec![0u8; 32768];
        let mut got = 0u32;
        let mut btype = WINHTTP_WEB_SOCKET_BUFFER_TYPE(0);
        let rc = unsafe { WinHttpWebSocketReceive(self.ws as *mut core::ffi::c_void, buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, &mut got, &mut btype) };
        if rc == 0 {
            if btype == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE {
                return DouyuRecv::Closed;
            }
            buf.truncate(got as usize);
            return DouyuRecv::Data(buf);
        }
        if rc == 12002 || rc == 12001 {
            return DouyuRecv::Timeout;
        }
        DouyuRecv::Err(rc)
    }
}

pub fn fetch_douyu_vip(rid: &str) -> Result<u64, String> {
    let rid = rid.trim();
    if rid.is_empty() || !rid.chars().all(|c| c.is_ascii_digit()) {
        return Err("房间号无效".into());
    }
    let mut last = String::new();
    for port in [6672u16, 6673, 6674] {
        match run_douyu_port(rid, port) {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if last.contains("超时") || last.contains("关闭") {
                    break;
                }
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_hub_drops_results_from_superseded_requests() {
        let mut hub = LiveViewerHub::new();
        hub.gen = 2;
        hub.tx.send((1, "bilibili".into(), "1".into(), Ok(10))).unwrap();
        hub.tx.send((2, "douyu".into(), "2".into(), Ok(20))).unwrap();
        let events = hub.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].platform, "douyu");
        assert_eq!(events[0].room_id, "2");
        assert_eq!(events[0].value, Some(20));
    }

    #[test]
    fn douyu_sign_matches_synthetic_vectors() {
        let hb = md5_iter_sign("synthetic-seed-1", "synthetic-key-1", 1, "synthetic-device-0001");
        assert_eq!(hb, "842c014e585782521330fa3e1535faa0");
        let vk = crate::live_ext::douyu::md5_hex(&format!("{}{}{}", "1700000000", DOUYU_SECRET, "synthetic-device-0002"));
        assert_eq!(vk, "fe4841c2adb1cdefc457b3c0115d60f4");
        let lsig = crate::live_ext::douyu::md5_hex(&format!("{}{}{}", "synthetic-rand-3", "synthetic-key-3", "synthetic-device-0003"));
        assert_eq!(lsig, "fd849285d9c4f29db6bbfb8a7e7e6126");
    }

    #[test]
    fn douyu_stt_header_and_fields() {
        let f = douyu_stt("type@=get/msgtype@=oni/");
        assert_eq!(f.len(), 12 + "type@=get/msgtype@=oni/".len() + 1);
        assert_eq!(u32::from_le_bytes([f[0], f[1], f[2], f[3]]) as usize, f.len() - 4);
        assert_eq!(u32::from_le_bytes([f[8], f[9], f[10], f[11]]), 0x2b1);
        let s = "xx type@=oni/vn@=7204/rid@=20001/list@=a/un@=7204/";
        assert_eq!(douyu_field_after(s, "type@=oni", "vn@=").as_deref(), Some("7204"));
    }

    #[test]
    fn bili_packets_parse_online_rank_count() {
        let msg = r#"{"cmd":"ONLINE_RANK_COUNT","data":{"count":2319,"count_text":"2319","online_count":2319}}"#;
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&((16 + msg.len()) as u32).to_be_bytes());
        pkt.extend_from_slice(&16u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&5u32.to_be_bytes());
        pkt.extend_from_slice(&1u32.to_be_bytes());
        pkt.extend_from_slice(msg.as_bytes());
        let mut out = Vec::new();
        parse_bili_packets(&pkt, &mut out, 0);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("ONLINE_RANK_COUNT"));
    }

    #[test]
    fn bili_gold_rank_parses_items_and_groups() {
        let v: Value = serde_json::from_str(
            r#"{"code":0,"data":{"onlineNum":321,"OnlineRankItem":[{"userRank":1,"uid":1001,"name":"甲","face":"https://i2.hdslb.com/bfs/face/a.jpg","score":900,"guard_level":0,"wealth_level":28},{"userRank":2,"uid":"1002","name":"乙","face":"https://i1.hdslb.com/bfs/face/b.jpg","score":500,"guard_level":3,"wealth_level":41},{"userRank":3,"uid":1003,"name":"","face":"","score":1,"wealth_level":1}]}}"#,
        )
        .unwrap();
        let d = parse_bilibili_rank_value(&v).unwrap();
        assert_eq!(d.online, Some(321));
        assert_eq!(d.ranks.len(), 2);
        assert_eq!(d.ranks[0].rank, 1);
        assert_eq!(d.ranks[0].nickname, "甲");
        assert_eq!(d.ranks[0].avatar, "https://i0.hdslb.com/bfs/face/a.jpg");
        assert_eq!(d.ranks[1].level, 41);
        assert_eq!(d.groups[0][0].desc, "高能榜");
        assert_eq!(d.groups[0][0].count, 2);
        assert_eq!(d.groups[1][0].seats[0].nickname, "乙");
    }

    #[test]
    fn douyu_nested_rank_payloads_parse() {
        let oul = "uid@AA=11@ASnn@AA=甲@ASicon@AA=avatar_v3@AAS202307@AASabc@ASlv@AA=19@ASrk@AA=0@ASpt@AA=2400@AS@Suid@AA=22@ASnn@AA=乙@ASicon@AA=avatar@AASdefault@AAS07@ASlv@AA=32@ASrk@AA=0@ASpt@AA=1600@AS";
        let r = parse_douyu_oul(oul);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].nickname, "甲");
        assert_eq!(r[0].avatar, "https://apic.douyucdn.cn/upload/avatar_v3/202307/abc_big.jpg");
        assert_eq!(r[0].level, 19);
        assert_eq!(r[0].score, 2400);
        assert_eq!(r[1].rank, 2);
        let dayrk = "uid@AA=31@AScrk@AA=1@ASnickname@AA=丙@ASgold@AA=8400@ASlevel@AA=36@ASicon@AA=avatar_v3@AAS202502@AASxyz@AS@S";
        let d = parse_douyu_dayrk(dayrk);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].nickname, "丙");
        assert_eq!(d[0].score, 8400);
        assert_eq!(d[0].rank, 1);
        let ovl = "uid@AA=41@ASnn@AA=丁@ASicon@AA=avatar@AASdefault@AAS18@ASlv@AA=43@ASrk@AA=0@AS@S";
        let g = parse_douyu_ovl(ovl, 73);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].desc, "贵宾");
        assert_eq!(g[0].count, 73);
        assert_eq!(g[0].seats[0].nickname, "丁");
        let data = build_douyu_rank_data(r, d, g);
        assert_eq!(data.ranks.len(), 2);
        assert_eq!(data.groups[0][0].desc, "贡献榜");
        assert_eq!(data.groups[1][0].count, 73);
    }

    #[test]
    fn rank_hub_drops_superseded_results() {
        let mut hub = LiveViewerHub::new();
        hub.rank_gen = 2;
        let d = ExtRankData { ranks: Vec::new(), groups: [Vec::new(), Vec::new()], online: Some(7) };
        hub.rank_tx.send((1, "bilibili".into(), "1".into(), Ok(d.clone()))).unwrap();
        hub.rank_tx.send((2, "douyu".into(), "2".into(), Ok(d))).unwrap();
        let events = hub.poll();
        assert!(events.iter().all(|e| e.ranks.is_none() || e.platform == "douyu"));
        let ev = events.iter().find(|e| e.platform == "douyu").unwrap();
        assert_eq!(ev.value, Some(7));
        assert!(ev.ranks.is_some());
    }

    #[test]
    fn cancel_ranks_drops_inflight_results() {
        let mut hub = LiveViewerHub::new();
        hub.rank_gen = 1;
        let d = ExtRankData { ranks: Vec::new(), groups: [Vec::new(), Vec::new()], online: None };
        hub.rank_tx.send((1, "douyu".into(), "2".into(), Ok(d))).unwrap();
        hub.cancel_ranks();
        assert!(hub.poll().iter().all(|e| e.ranks.is_none() && e.rank_err.is_none()));
    }

}
