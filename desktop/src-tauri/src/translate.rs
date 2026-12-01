//! Traducción automática de letras (servicios públicos de Google Translate, sin clave).
//! Se llama solo cuando eliges ver la letra traducida; el resultado se guarda en caché en la app.
//!
//! Hay tres caminos, del más rápido al más seguro, porque Google a veces rechaza alguno:
//!  1. POST a translate_a/single con varias líneas juntas (sin límite de URL).
//!  2. GET a translate_a/t con un parámetro q por línea (una traducción por línea, sin depender del salto de línea).
//!  3. Línea por línea.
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

pub async fn translate_lines(lines: Vec<String>, target: String) -> Result<Translated, String> {
    let c = client()?;
    let idx: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let mut result = vec![String::new(); lines.len()];
    let mut langs: Vec<String> = vec![];
    let mut last_err = String::new();

    for chunk in chunks(&lines, &idx, 1500, 60) {
        // 1) todas juntas
        let q = chunk.iter().map(|&i| lines[i].trim()).collect::<Vec<_>>().join("\n");
        match single(&c, &q, &target).await {
            Ok((text, lang)) => {
                if !lang.is_empty() {
                    langs.push(lang);
                }
                let parts: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
                if parts.len() == chunk.len() {
                    for (k, &i) in chunk.iter().enumerate() {
                        result[i] = parts[k].trim().to_string();
                    }
                    continue;
                }
            }
            Err(e) => last_err = e,
        }
        // 2) una por q, en grupos pequeños (la URL no debe ser larga)
        for sub in chunks(&lines, &chunk, 220, 12) {
            let qs: Vec<&str> = sub.iter().map(|&i| lines[i].trim()).collect();
            match multi(&c, &qs, &target).await {
                Ok((tr, lang)) => {
                    if !lang.is_empty() {
                        langs.push(lang);
                    }
                    for (k, &i) in sub.iter().enumerate() {
                        result[i] = tr[k].trim().to_string();
                    }
                }
                Err(e) => {
                    last_err = e;
                    // 3) línea por línea
                    for &i in &sub {
                        match single(&c, lines[i].trim(), &target).await {
                            Ok((t, lang)) => {
                                if !lang.is_empty() {
                                    langs.push(lang);
                                }
                                result[i] = t.trim().to_string();
                            }
                            Err(e) => last_err = e,
                        }
                    }
                }
            }
        }
    }

    if !idx.is_empty() && idx.iter().all(|&i| result[i].is_empty()) {
        return Err(if last_err.is_empty() { "no se pudo traducir".into() } else { last_err });
    }
    // idioma más frecuente
    langs.sort();
    let lang = langs
        .chunk_by(|a, b| a == b)
        .max_by_key(|g| g.len())
        .and_then(|g| g.first().cloned())
        .unwrap_or_default();
    Ok(Translated { lang, lines: result })
}
