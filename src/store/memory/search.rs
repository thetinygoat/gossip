use super::{ACTIVE, FIELDS, Memory, row};
use anyhow::Result;
use candle_core::{DType, Device};
use fastembed::BertTextEmbedding;
use rusqlite::{Connection, params};
use std::collections::BTreeMap;

pub(super) const MODEL: &str = "BAAI/bge-small-en-v1.5";
// Heuristics for this model. A write should interrupt the agent only for close matches.
const REVIEW_SIMILARITY: f32 = 0.83;
const RECALL_SIMILARITY: f32 = 0.65;

fn reciprocal_rank(index: usize) -> f64 {
    1.0 / (60 + index + 1) as f64
}

pub struct Encoder(BertTextEmbedding);

impl Encoder {
    pub fn load() -> Result<Self> {
        Ok(Self(BertTextEmbedding::from_hf(
            MODEL,
            &Device::Cpu,
            DType::F32,
            512,
        )?))
    }

    pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
        self.0
            .embed(&[text])?
            .pop()
            .ok_or_else(|| anyhow::anyhow!("empty embedding response"))
    }
}

pub(super) fn encode(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|v| v.to_le_bytes()).collect()
}

// FastEmbed normalizes both vectors, so their dot product is cosine similarity.
fn similarity(query: &[f32], blob: &[u8]) -> Option<f32> {
    if blob.len() != std::mem::size_of_val(query) {
        return None;
    }
    Some(
        query
            .iter()
            .zip(blob.as_chunks::<4>().0)
            .map(|(a, b)| a * f32::from_le_bytes(*b))
            .sum(),
    )
}

fn words(text: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "and", "are", "at", "by", "do", "does", "for", "from", "how", "in", "is", "it",
        "of", "on", "or", "our", "the", "to", "what", "when", "which", "why", "we", "with",
    ];
    let mut tokens = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let word = word.to_lowercase();
        if word.is_empty() || STOP_WORDS.contains(&word.as_str()) {
            continue;
        }
        if !tokens.contains(&word) {
            tokens.push(word);
        }
    }
    tokens
}

pub(super) fn find(
    db: &Connection,
    query: &str,
    vector: Option<&[f32]>,
    now: i64,
    reviewing: bool,
) -> Result<Vec<Memory>> {
    let terms = words(query);
    let mut ranks = BTreeMap::<i64, f64>::new();
    // Reciprocal rank fusion lets keyword and vector matches vote on the same scale.
    if !terms.is_empty() {
        let expression = terms
            .iter()
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut stmt = db.prepare(&format!(
            "SELECT m.id,m.content FROM memory_fts f
            JOIN memories m ON m.id=f.rowid WHERE {ACTIVE} AND memory_fts MATCH ?2
            ORDER BY rank, m.id DESC LIMIT 30"
        ))?;
        let mut rows = stmt.query(params![now, expression])?;
        let mut rank = 0;
        while let Some(r) = rows.next()? {
            if reviewing {
                let other = words(&r.get::<_, String>(1)?);
                let overlap = terms.iter().filter(|w| other.contains(w)).count();
                if overlap * 2 < terms.len().max(other.len()) {
                    continue;
                }
            }
            ranks.insert(r.get(0)?, reciprocal_rank(rank));
            rank += 1;
        }
    }
    if let Some(vector) = vector {
        let minimum = if reviewing {
            REVIEW_SIMILARITY
        } else {
            RECALL_SIMILARITY
        };
        let mut stmt = db.prepare(&format!(
            "SELECT id,embedding FROM memories
            WHERE {ACTIVE} AND model=?2 AND embedding IS NOT NULL"
        ))?;
        let mut rows = stmt.query(params![now, MODEL])?;
        let mut matches = Vec::new();
        while let Some(r) = rows.next()? {
            if let Some(score) = similarity(vector, r.get_ref(1)?.as_blob()?)
                && score >= minimum
            {
                matches.push((r.get::<_, i64>(0)?, score));
            }
        }
        matches.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        for (i, (id, _)) in matches.into_iter().take(30).enumerate() {
            *ranks.entry(id).or_default() += reciprocal_rank(i);
        }
    }
    let mut ranked: Vec<_> = ranks.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
    let mut stmt = db.prepare(&format!("SELECT {FIELDS} FROM memories WHERE id=?1"))?;
    Ok(ranked
        .into_iter()
        .take(5)
        .map(|(id, _)| stmt.query_row([id], row))
        .collect::<rusqlite::Result<_>>()?)
}
