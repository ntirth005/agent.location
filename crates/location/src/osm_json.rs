//! Reads OpenStreetMap JSON one element at a time.
//!
//! A dense square kilometre is about 20 MB of text, and several times that as a JSON tree, which
//! is more than a small server has. So nothing here builds the tree: each element is handed over
//! and dropped, and only a few answers are held at once, whoever asked for them.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

/// Answers in memory at the same time, across all visitors.
const HELD_AT_ONCE: usize = 2;
const MAX_ANSWER_BYTES: usize = 64 * 1024 * 1024;

static HELD: Semaphore = Semaphore::const_new(HELD_AT_ONCE);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Element {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub tags: Map<String, Value>,
    /// Node ids of a way (OSM API).
    pub nodes: Vec<i64>,
    /// Points of a way (Overpass `out geom`).
    pub geometry: Vec<Option<Point>>,
}

#[derive(Debug, Deserialize)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
}

/// Downloads an answer and hands over its elements in order.
pub async fn read_elements(mut resp: reqwest::Response, each: impl FnMut(Element)) -> Result<()> {
    let _held = HELD.acquire().await.context("map reader closed")?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("download broke off")? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            bail!("answer too large");
        }
        body.extend_from_slice(&chunk);
    }
    each_element(&body, each)
}

/// Hands over the elements of a JSON answer in order. Fails if the server reported an error in it.
pub fn each_element(body: &[u8], each: impl FnMut(Element)) -> Result<()> {
    let mut json = serde_json::Deserializer::from_slice(body);
    let remark = Answer(each).deserialize(&mut json).context("invalid JSON")?;
    // Overpass reports query timeouts and overload as `remark` on an HTTP 200.
    match remark {
        Some(r) if r.contains("error") => bail!("{r}"),
        _ => Ok(()),
    }
}

struct Answer<F>(F);

impl<'de, F: FnMut(Element)> DeserializeSeed<'de> for Answer<F> {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, F: FnMut(Element)> Visitor<'de> for Answer<F> {
    type Value = Option<String>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an OpenStreetMap answer")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut remark = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "elements" => map.next_value_seed(Elements(&mut self.0))?,
                "remark" => remark = Some(map.next_value()?),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(remark)
    }
}

struct Elements<'a, F>(&'a mut F);

impl<'de, F: FnMut(Element)> DeserializeSeed<'de> for Elements<'_, F> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de, F: FnMut(Element)> Visitor<'de> for Elements<'_, F> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a list of elements")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(el) = seq.next_element::<Element>()? {
            (self.0)(el);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hands_over_elements_and_reports_server_errors() {
        let mut seen = Vec::new();
        let body = br#"{"version":0.6,"bounds":{"minlat":1},"elements":[
            {"type":"node","id":1,"lat":1.5,"lon":2.5,"user":"x"},
            {"type":"way","id":2,"nodes":[1,3],"tags":{"highway":"primary"}},
            {"type":"way","id":3,"geometry":[{"lat":1,"lon":2},null]},
            {"type":"relation","id":4,"members":[{"ref":1}]}]}"#;
        each_element(body, |el| seen.push(el)).unwrap();
        assert_eq!(seen.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!((seen[0].lat, seen[0].lon), (Some(1.5), Some(2.5)));
        assert_eq!((seen[1].nodes.len(), seen[1].tags.len(), seen[2].geometry.len()), (2, 1, 2));

        let overloaded = br#"{"elements":[],"remark":"runtime error: Query timed out"}"#;
        assert!(each_element(overloaded, |_| ()).is_err());
        assert!(each_element(b"<html>busy</html>", |_| ()).is_err());
    }
}
