//! Traducción automática de letras (servicios públicos de Google Translate, sin clave).
//! Se llama solo cuando eliges ver la letra traducida; el resultado se guarda en caché en la app.
//!
//! Se prueba primero Microsoft y, si falla, Google:
//!  1. Traductor de Microsoft Edge: toda la letra en una sola petición, una traducción por línea.
//!  2. Google (translate_a/single y translate_a/t), con pausa de 15 min si responde 429.
//! Si algo falla en un trozo, se sigue con el resto: es mejor una letra casi completa que nada.

use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
pub struct Translated {
    /// Idioma detectado de la letra original ("en", "ja", "ko"…)
    pub lang: String,
    /// Una traducción por cada línea recibida (vacía si no había texto o no se pudo)
    pub lines: Vec<String>,
}

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(UA)
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())
}

async fn get_json(req: reqwest::RequestBuilder) -> Result<Value, String> {
    let resp = req.send().await.map_err(|e| format!("sin conexión ({e})"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("el traductor respondió {status}"));
    }
    serde_json::from_str(&body).map_err(|_| "respuesta inesperada del traductor".to_string())
}

/// Camino 1: varias líneas unidas con salto de línea. Devuelve (texto, idioma).
async fn single(c: &reqwest::Client, q: &str, target: &str) -> Result<(String, String), String> {
    let url = format!("https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={target}&dt=t&ie=UTF-8&oe=UTF-8");
    let body = url::form_urlencoded::Serializer::new(String::new()).append_pair("q", q).finish();
    let req = c.post(url).header("Content-Type", "application/x-www-form-urlencoded;charset=utf-8").body(body);
    let v = get_json(req).await?;
    let mut out = String::new();
    if let Some(segs) = v.get(0).and_then(|s| s.as_array()) {
        for seg in segs {
            if let Some(t) = seg.get(0).and_then(|t| t.as_str()) {
                out.push_str(t);
            }
        }
    }
    let lang = v.get(2).and_then(|l| l.as_str()).unwrap_or("").to_string();
    if out.trim().is_empty() {
        return Err("el traductor no devolvió texto".into());
    }
    Ok((out, lang))
}

/// Camino 2: una traducción por cada q. Devuelve (traducciones, idioma).
async fn multi(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let mut params: Vec<(&str, &str)> = vec![("client", "gtx"), ("sl", "auto"), ("tl", target)];
    for q in qs {
        params.push(("q", q));
    }
    let url = reqwest::Url::parse_with_params("https://translate.googleapis.com/translate_a/t", &params).map_err(|e| e.to_string())?;
    let v = get_json(c.get(url)).await?;
    // Formatos posibles: "texto" | ["texto","en"] | [["texto","en"], …] | ["t1","t2"]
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
        return Err("el traductor devolvió otro número de líneas".into());
    }
    let lang = items.iter().map(|i| i.1.clone()).find(|l| !l.is_empty()).unwrap_or_default();
    Ok((items.into_iter().map(|i| i.0).collect(), lang))
}

fn chunks(lines: &[String], idx: &[usize], max_chars: usize, max_lines: usize) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = vec![];
    let mut cur: Vec<usize> = vec![];
    let mut len = 0;
    for &i in idx {
        let l = lines[i].trim().chars().count() + 1;
        if !cur.is_empty() && (len + l > max_chars || cur.len() >= max_lines) {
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

// ───────── Microsoft (traductor gratuito de Edge) ─────────
// Recibe una lista de líneas y devuelve una traducción por línea: no depende de saltos de línea.

static MS_TOKEN: std::sync::Mutex<Option<(String, std::time::Instant)>> = std::sync::Mutex::new(None);
/// Pausa tras un "429 Too Many Requests" de Google, para no empeorar el bloqueo
static GOOGLE_COOLDOWN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

async fn ms_token(c: &reqwest::Client) -> Result<String, String> {
    if let Some((t, at)) = MS_TOKEN.lock().unwrap().clone() {
        if at.elapsed() < std::time::Duration::from_secs(8 * 60) {
            return Ok(t);
        }
    }
    let resp = c.get("https://edge.microsoft.com/translate/auth").send().await.map_err(|e| format!("sin conexión ({e})"))?;
    if !resp.status().is_success() {
        return Err(format!("Microsoft respondió {}", resp.status()));
    }
    let t = resp.text().await.map_err(|e| e.to_string())?.trim().to_string();
    if t.len() < 20 {
        return Err("Microsoft no dio acceso".into());
    }
    *MS_TOKEN.lock().unwrap() = Some((t.clone(), std::time::Instant::now()));
    Ok(t)
}

async fn microsoft(c: &reqwest::Client, qs: &[&str], target: &str) -> Result<(Vec<String>, String), String> {
    let token = ms_token(c).await?;
    let body: Vec<Value> = qs.iter().map(|q| serde_json::json!({ "Text": q })).collect();
    let url = format!("https://api-edge.cognitive.microsofttranslator.com/translate?from=&to={target}&api-version=3.0");
    let resp = c
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(&body).map_err(|e| e.to_string())?)
        .send()
        .await
        .map_err(|e| format!("sin conexión ({e})"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if status.as_u16() == 401 {
        *MS_TOKEN.lock().unwrap() = None;
    }
    if !status.is_success() {
        return Err(format!("Microsoft respondió {status}"));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| "respuesta inesperada de Microsoft".to_string())?;
    let arr = v.as_array().ok_or("respuesta inesperada de Microsoft")?;
    if arr.len() != qs.len() {
        return Err("Microsoft devolvió otro número de líneas".into());
    }
    let mut langs: Vec<String> = vec![];
    let out = arr
        .iter()
        .map(|it| {
            if let Some(l) = it.pointer("/detectedLanguage/language").and_then(|l| l.as_str()) {
                langs.push(l.to_string());
            }
            it.pointer("/translations/0/text").and_then(|t| t.as_str()).unwrap_or("").to_string()
        })
        .collect();
    Ok((out, most_common(langs)))
}

fn most_common(mut langs: Vec<String>) -> String {
    langs.sort();
    langs
        .chunk_by(|a, b| a == b)
        .max_by_key(|g| g.len())
        .and_then(|g| g.first().cloned())
        .unwrap_or_default()
}

fn google_paused() -> bool {
    GOOGLE_COOLDOWN.lock().unwrap().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(15 * 60))
}
fn note_google_error(e: &str) {
    if e.contains("429") {
        *GOOGLE_COOLDOWN.lock().unwrap() = Some(std::time::Instant::now());
    }
}

pub async fn translate_lines(lines: Vec<String>, target: String) -> Result<Translated, String> {
    let c = client()?;
    let idx: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let mut result = vec![String::new(); lines.len()];
    let mut langs: Vec<String> = vec![];
    let mut errors: Vec<String> = vec![];

    for chunk in chunks(&lines, &idx, 9000, 200) {
        let qs: Vec<&str> = chunk.iter().map(|&i| lines[i].trim()).collect();
        // 1) Microsoft: una petición para toda la letra
        match microsoft(&c, &qs, &target).await {
            Ok((tr, lang)) => {
                langs.push(lang);
                for (k, &i) in chunk.iter().enumerate() {
                    result[i] = tr[k].trim().to_string();
                }
                continue;
            }
            Err(e) => errors.push(e),
        }
        // 2) Google, sin insistir si nos pidió esperar
        if google_paused() {
            errors.push("Google pidió esperar unos minutos".into());
            continue;
        }
        for sub in chunks(&lines, &chunk, 1500, 60) {
            let q = sub.iter().map(|&i| lines[i].trim()).collect::<Vec<_>>().join("\n");
            match single(&c, &q, &target).await {
                Ok((text, lang)) => {
                    langs.push(lang);
                    let parts: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
                    if parts.len() == sub.len() {
                        for (k, &i) in sub.iter().enumerate() {
                            result[i] = parts[k].trim().to_string();
                        }
                    } else {
                        // si cambió el número de líneas, una consulta con una q por línea
                        let qs: Vec<&str> = sub.iter().map(|&i| lines[i].trim()).collect();
                        match multi(&c, &qs, &target).await {
                            Ok((tr, _)) => {
                                for (k, &i) in sub.iter().enumerate() {
                                    result[i] = tr[k].trim().to_string();
                                }
                            }
                            Err(e) => { note_google_error(&e); errors.push(e) }
                        }
                    }
                }
                Err(e) => {
                    note_google_error(&e);
                    errors.push(e);
                    break;
                }
            }
        }
    }

    if !idx.is_empty() && idx.iter().all(|&i| result[i].is_empty()) {
        errors.dedup();
        return Err(if errors.is_empty() { "no se pudo traducir".into() } else { errors.join(" · ") });
    }
    let lang = most_common(langs.into_iter().filter(|l| !l.is_empty()).collect());
    Ok(Translated { lang, lines: result })
}
