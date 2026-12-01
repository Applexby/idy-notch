//! Traducción automática de letras (servicio público de Google Translate, sin clave).
//! Se llama solo cuando eliges ver la letra traducida; el resultado se guarda en caché en la app.

use serde::Serialize;

#[derive(Serialize)]
pub struct Translated {
    /// Idioma detectado de la letra original ("en", "ja", "ko"…)
    pub lang: String,
    /// Una traducción por cada línea recibida (vacía si no había texto)
    pub lines: Vec<String>,
}

const MAX_Q: usize = 1600; // caracteres por petición (la URL no debe ser muy larga)

async fn request(client: &reqwest::Client, q: &str, target: &str) -> Result<(String, String), String> {
    let url = reqwest::Url::parse_with_params(
        "https://translate.googleapis.com/translate_a/single",
        &[("client", "gtx"), ("sl", "auto"), ("tl", target), ("dt", "t"), ("q", q)],
    )
    .map_err(|e| e.to_string())?;
    let body = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Sin conexión con el traductor: {e}"))?
        .error_for_status()
        .map_err(|e| format!("El traductor no respondió: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let mut out = String::new();
    if let Some(segs) = v.get(0).and_then(|s| s.as_array()) {
        for seg in segs {
            if let Some(t) = seg.get(0).and_then(|t| t.as_str()) {
                out.push_str(t);
            }
        }
    }
    let lang = v.get(2).and_then(|l| l.as_str()).unwrap_or("").to_string();
    Ok((out, lang))
}

pub async fn translate_lines(lines: Vec<String>, target: String) -> Result<Translated, String> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) IDY")
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    // Solo las líneas con texto, agrupadas en trozos
    let idx: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let mut chunks: Vec<Vec<usize>> = vec![];
    let mut cur: Vec<usize> = vec![];
    let mut len = 0;
    for &i in &idx {
        let l = lines[i].trim().chars().count() + 1;
        if !cur.is_empty() && len + l > MAX_Q {
            chunks.push(std::mem::take(&mut cur));
            len = 0;
        }
        cur.push(i);
        len += l;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    let mut result = vec![String::new(); lines.len()];
    let mut langs: Vec<String> = vec![];
    for chunk in chunks {
        let q = chunk.iter().map(|&i| lines[i].trim()).collect::<Vec<_>>().join("\n");
        let (text, lang) = request(&client, &q, &target).await?;
        if !lang.is_empty() {
            langs.push(lang);
        }
        let parts: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
        if parts.len() == chunk.len() {
            for (k, &i) in chunk.iter().enumerate() {
                result[i] = parts[k].trim().to_string();
            }
        } else {
            // Si el traductor unió o separó líneas, se traducen una a una
            for &i in &chunk {
                if let Ok((t, _)) = request(&client, lines[i].trim(), &target).await {
                    result[i] = t.trim().to_string();
                }
            }
        }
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
