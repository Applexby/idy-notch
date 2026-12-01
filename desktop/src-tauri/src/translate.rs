//! Traducción automática de letras, sin claves ni cuentas.
//! Se llama solo cuando eliges ver la letra traducida; el resultado se guarda en caché en la app.
//!
//! Los traductores gratuitos a veces limitan o cambian, así que se prueban varios en orden
//! y para cada trozo de la letra gana el primero que responda bien:
//!   1. Bing Translator (Microsoft)
//!   2. Google Translate (translate_a/single)
//!   3. Google Translate (cliente de diccionario, una consulta por línea)
//!   4. Lingva (servidores públicos que consultan Google desde otra conexión)
//! Si un servicio responde 429 (demasiadas consultas), se deja descansar 15 minutos.

use serde::Serialize;
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Serialize)]
pub struct Translated {
    /// Idioma detectado de la letra original ("en", "ja", "ko"…)
    pub lang: String,
    /// Una traducción por cada línea recibida (vacía si no había texto o no se pudo)
    pub lines: Vec<String>,
}

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(UA)
        .cookie_store(true)
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())
}

// ───────── descansos tras 429 ─────────
static PAUSED: Mutex<Vec<(&'static str, Instant)>> = Mutex::new(Vec::new());
fn paused(name: &str) -> bool {
    PAUSED.lock().unwrap().iter().any(|(n, t)| *n == name && t.elapsed() < Duration::from_secs(15 * 60))
}
fn note_error(name: &'static str, e: &str) {
    if e.contains("429") {
        let mut p = PAUSED.lock().unwrap();
        p.retain(|(n, _)| *n != name);
        p.push((name, Instant::now()));
    }
}

async fn send_text(req: reqwest::RequestBuilder, who: &str) -> Result<String, String> {
    let resp = req.send().await.map_err(|_| format!("{who}: sin conexión"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("{who} respondió {}", status.as_u16()));
    }
    Ok(body)
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

/// Separa el texto traducido en tantas líneas como se enviaron (o falla si no cuadra)
fn split_lines(text: &str, n: usize) -> Result<Vec<String>, String> {
    let parts: Vec<String> = text.trim_end_matches('\n').split('\n').map(|p| p.trim().to_string()).collect();
    if parts.len() == n {
        Ok(parts)
    } else {
        Err("las líneas no cuadraron".into())
    }
}

// ───────── 1. Bing ─────────
struct BingSession {
    ig: String,
    iid: String,
    key: String,
    token: String,
    at: Instant,
}
static BING: Mutex<Option<BingSession>> = Mutex::new(None);

fn grab<'a>(html: &'a str, start: &str, end: char) -> Option<&'a str> {
    let i = html.find(start)? + start.len();
    let rest = &html[i..];
    let j = rest.find(end)?;
    Some(&rest[..j])
}

async fn bing_session(c: &reqwest::Client) -> Result<(String, String, String, String), String> {
    if let Some(s) = BING.lock().unwrap().as_ref() {
        if s.at.elapsed() < Duration::from_secs(20 * 60) {
            return Ok((s.ig.clone(), s.iid.clone(), s.key.clone(), s.token.clone()));
        }
    }
    let html = send_text(c.get("https://www.bing.com/translator"), "Bing").await?;
    let ig = grab(&html, "IG:\"", '"').ok_or("Bing: no dio sesión")?.to_string();
    let iid = grab(&html, "data-iid=\"", '"').unwrap_or("translator.5028").to_string();
    let params = grab(&html, "params_AbusePreventionHelper = [", ']').ok_or("Bing: no dio sesión")?;
    let mut it = params.splitn(3, ',');
    let key = it.next().unwrap_or("").trim().to_string();
    let token = it.next().unwrap_or("").trim().trim_matches('"').to_string();
    if key.is_empty() || token.is_empty() {
        return Err("Bing: no dio sesión".into());
    }
    *BING.lock().unwrap() = Some(BingSession { ig: ig.clone(), iid: iid.clone(), key: key.clone(), token: token.clone(), at: Instant::now() });
    Ok((ig, iid, key, token))
}

async fn bing(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let (ig, iid, key, token) = bing_session(c).await?;
    let text = qs.join("\n");
    let url = format!("https://www.bing.com/ttranslatev3?isVertical=1&IG={ig}&IID={iid}");
    let body = send_text(
        c.post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Referer", "https://www.bing.com/translator")
            .body(form(&[("fromLang", "auto-detect"), ("to", target), ("text", &text), ("token", &token), ("key", &key)])),
        "Bing",
    )
    .await?;
    let v: Value = serde_json::from_str(&body).map_err(|_| "Bing: respuesta inesperada")?;
    let Some(first) = v.as_array().and_then(|a| a.first()) else {
        *BING.lock().unwrap() = None; // sesión vencida: se pide otra la próxima vez
        return Err("Bing: sesión rechazada".into());
    };
    let out = first.pointer("/translations/0/text").and_then(|t| t.as_str()).ok_or("Bing: sin texto")?;
    let lang = first.pointer("/detectedLanguage/language").and_then(|t| t.as_str()).unwrap_or("").to_string();
    Ok((split_lines(out, qs.len())?, lang))
}

// ───────── 2. Google (single) ─────────
async fn google(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let url = format!("https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={target}&dt=t&ie=UTF-8&oe=UTF-8");
    let q = qs.join("\n");
    let body = send_text(
        c.post(url).header("Content-Type", "application/x-www-form-urlencoded;charset=utf-8").body(form(&[("q", &q)])),
        "Google",
    )
    .await?;
    let v: Value = serde_json::from_str(&body).map_err(|_| "Google: respuesta inesperada")?;
    let mut out = String::new();
    for seg in v.get(0).and_then(|s| s.as_array()).into_iter().flatten() {
        if let Some(t) = seg.get(0).and_then(|t| t.as_str()) {
            out.push_str(t);
        }
    }
    let lang = v.get(2).and_then(|l| l.as_str()).unwrap_or("").to_string();
    Ok((split_lines(&out, qs.len())?, lang))
}

// ───────── 3. Google (diccionario, una q por línea) ─────────
async fn google_dict(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let mut params: Vec<(&str, &str)> = vec![("client", "dict-chrome-ex"), ("sl", "auto"), ("tl", target)];
    for q in qs {
        params.push(("q", q));
    }
    let url = reqwest::Url::parse_with_params("https://clients5.google.com/translate_a/t", &params).map_err(|e| e.to_string())?;
    let body = send_text(c.get(url), "Google").await?;
    let v: Value = serde_json::from_str(&body).map_err(|_| "Google: respuesta inesperada")?;
    let pick = |x: &Value| -> (String, String) {
        match x {
            Value::String(s) => (s.clone(), String::new()),
            Value::Array(a) => (
                a.first().and_then(|s| s.as_str()).unwrap_or("").to_string(),
                a.get(1).and_then(|s| s.as_str()).unwrap_or("").to_string(),
            ),
            _ => (String::new(), String::new()),
        }
    };
    let items: Vec<(String, String)> = match &v {
        Value::Array(a) if qs.len() > 1 => a.iter().map(pick).collect(),
        other => vec![pick(other)],
    };
    if items.len() != qs.len() {
        return Err("Google: las líneas no cuadraron".into());
    }
    let lang = items.iter().map(|i| i.1.clone()).find(|l| !l.is_empty()).unwrap_or_default();
    Ok((items.into_iter().map(|i| i.0.trim().to_string()).collect(), lang))
}

// ───────── 4. Lingva ─────────
async fn lingva(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let q = qs.join("\n");
    let enc: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>().replace('+', "%20");
    let mut last = String::from("Lingva: sin respuesta");
    for host in ["https://lingva.ml", "https://lingva.lunar.icu", "https://translate.plausibility.cloud"] {
        let url = format!("{host}/api/v1/auto/{target}/{enc}");
        match send_text(c.get(url), "Lingva").await {
            Ok(body) => {
                let Ok(v) = serde_json::from_str::<Value>(&body) else { continue };
                if let Some(t) = v.get("translation").and_then(|t| t.as_str()) {
                    let lang = v.pointer("/info/detectedSource").and_then(|l| l.as_str()).unwrap_or("").to_string();
                    return Ok((split_lines(t, qs.len())?, lang));
                }
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn chunks(lines: &[String], idx: &[usize], max_chars: usize) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = vec![];
    let mut cur: Vec<usize> = vec![];
    let mut len = 0;
    for &i in idx {
        let l = lines[i].trim().chars().count() + 1;
        if !cur.is_empty() && (len + l > max_chars || cur.len() >= 40) {
            out.push(std::mem::take(&mut cur));
            len = 0;
        }
        cur.push(i);
        len += l;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn most_common(mut langs: Vec<String>) -> String {
    langs.retain(|l| !l.is_empty());
    langs.sort();
    langs
        .chunk_by(|a, b| a == b)
        .max_by_key(|g| g.len())
        .and_then(|g| g.first().cloned())
        .unwrap_or_default()
}

async fn try_provider(name: &'static str, c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    if paused(name) {
        return Err(format!("{name} pidió esperar unos minutos"));
    }
    let r = match name {
        "Bing" => bing(c, qs, target).await,
        "Google" => google(c, qs, target).await,
        "Google 2" => google_dict(c, qs, target).await,
        _ => lingva(c, qs, target).await,
    };
    if let Err(e) = &r {
        note_error(name, e);
    }
    r
}

pub async fn translate_lines(lines: Vec<String>, target: String) -> Result<Translated, String> {
    let c = client()?;
    let idx: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let mut result = vec![String::new(); lines.len()];
    let mut langs: Vec<String> = vec![];
    let mut errors: Vec<String> = vec![];
    // el que funcionó con el trozo anterior va primero en el siguiente
    let mut order: Vec<&'static str> = vec!["Bing", "Google", "Google 2", "Lingva"];

    // trozos de ~900 caracteres (límite de Bing y URLs razonables para los demás)
    for chunk in chunks(&lines, &idx, 900) {
        let qs: Vec<&str> = chunk.iter().map(|&i| lines[i].trim()).collect();
        let mut done = false;
        for k in 0..order.len() {
            let name = order[k];
            match try_provider(name, &c, &qs, &target).await {
                Ok((tr, lang)) => {
                    langs.push(lang);
                    for (j, &i) in chunk.iter().enumerate() {
                        result[i] = tr[j].clone();
                    }
                    order.remove(k);
                    order.insert(0, name);
                    done = true;
                    break;
                }
                Err(e) => errors.push(e),
            }
        }
        if !done && errors.iter().all(|e| e.contains("sin conexión")) {
            break; // no hay internet: no sigas intentando
        }
    }

    if !idx.is_empty() && idx.iter().all(|&i| result[i].is_empty()) {
        errors.dedup();
        return Err(if errors.is_empty() { "no se pudo traducir".into() } else { errors.join(" · ") });
    }
    Ok(Translated { lang: most_common(langs), lines: result })
}
