use crate::{AppState, CONFIG, Case, remove_html_tags};
use askama::Template;
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{Response, StatusCode, header},
    response::{Html, IntoResponse},
};
use bincode::config::standard;
use bytes::Bytes;
use harsh::Harsh;
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::sync::LazyLock;
use tantivy::{
    DocAddress, Score, TantivyDocument,
    collector::{Count, TopDocs},
    schema::Value,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

static EXPORT_LIMIT: LazyLock<usize> = LazyLock::new(|| CONFIG.export_limit.unwrap_or(10000));
static MAX_RESULTS: LazyLock<usize> = LazyLock::new(|| CONFIG.max_results.unwrap_or(50000));
static HARSH_IDS: LazyLock<Harsh> = LazyLock::new(|| {
    let hb = Harsh::builder();
    if let Some(s) = &CONFIG.id_salt {
        hb.salt(s.clone()).build().unwrap()
    } else {
        hb.build().unwrap()
    }
});

const CSV_CHUNK_BYTES: usize = 64 * 1024;
const CSV_CHANNEL_DEPTH: usize = 8;

#[derive(Clone, Debug)]
pub struct RequestLog {
    pub keywords: String,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

pub async fn health() -> &'static str {
    "OK"
}

#[derive(Template)]
#[template(path = "case.html", escape = "none")]
pub struct CasePage {
    case: Case,
}

pub async fn case(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if let Ok(mut id) = HARSH_IDS.decode(&id)
        && let Some(id) = id.pop()
        && let Some(v) = state.db.get((id as u32).to_be_bytes()).unwrap()
    {
        let (case, _): (Case, _) = bincode::decode_from_slice(&v, standard()).unwrap();
        let case = ProcessedCase::new(case).into_case();
        return into_response(&CasePage { case });
    }
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

#[derive(Debug, Deserialize)]
pub struct QuerySearch {
    q: Option<String>,
    offset: Option<usize>,
}

#[derive(Template)]
#[template(path = "search.html")]
pub struct SearchPage {
    search_meta: SearchMeta,
    cases: Vec<CaseData>,
}

#[derive(Serialize)]
struct SearchMeta {
    offset: usize,
    q: String,
    total: usize,
}

pub struct SearchHit {
    pub id: u32,
    pub case: Case,
}

async fn search_ids(
    limit: usize,
    Query(input): Query<QuerySearch>,
    State(state): State<AppState>,
) -> (IndexSet<u32>, SearchMeta, RequestLog) {
    let mut offset = input.offset.unwrap_or_default();
    if offset > *MAX_RESULTS {
        offset = *MAX_RESULTS
    }
    let q = input.q.unwrap_or_default();
    let log_keywords = q.clone();

    let mut ids: IndexSet<u32> = IndexSet::with_capacity(20);
    let mut total = 0;
    if !q.trim().is_empty() {
        let q = fast2s::convert(&q);
        let (query, _) = state.searcher.query_parser.parse_query_lenient(&q);
        let searcher = state.searcher.reader.searcher();
        let (doc_count, top_docs): (usize, Vec<(Score, DocAddress)>) = searcher
            .search(
                &query,
                &(
                    Count,
                    TopDocs::with_limit(limit)
                        .and_offset(offset)
                        .order_by_score(),
                ),
            )
            .unwrap_or_default();
        total = doc_count;

        for (_score, doc_address) in top_docs {
            if let Some(id) = searcher
                .doc::<TantivyDocument>(doc_address)
                .unwrap()
                .get_first(state.searcher.id)
                .unwrap()
                .as_u64()
            {
                ids.insert(id as u32);
            }
        }
    }

    let search_meta = SearchMeta { offset, q, total };
    let log = RequestLog {
        keywords: log_keywords,
        total,
        offset,
        limit,
    };
    (ids, search_meta, log)
}

async fn search_cases(
    limit: usize,
    query: Query<QuerySearch>,
    state: State<AppState>,
) -> (Vec<SearchHit>, SearchMeta, RequestLog) {
    let db = state.db.clone();
    let (ids, meta, log) = search_ids(limit, query, state).await;

    let mut hits = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(v) = db.get(id.to_be_bytes()).unwrap() {
            let (case, _): (Case, _) = bincode::decode_from_slice(&v, standard()).unwrap();
            hits.push(SearchHit { id, case });
        }
    }
    (hits, meta, log)
}

pub async fn search(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let (hits, search_meta, log) = search_cases(20, query, state).await;
    let cases = hits
        .into_iter()
        .map(|hit| {
            let SearchHit { id, case } = hit;
            CaseData::from_processed(id, &ProcessedCase::new(case), false)
        })
        .collect();
    let body = SearchPage { search_meta, cases };
    let mut res = into_response(&body);
    res.extensions_mut().insert(log);
    res
}

pub async fn api_search(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let (hits, search_meta, log) = search_cases(20, query, state).await;
    let cases = hits
        .into_iter()
        .map(|hit| {
            let SearchHit { id, case } = hit;
            CaseData::from_processed(id, &ProcessedCase::new(case), true)
        })
        .collect();
    let search_data = SearchData { search_meta, cases };
    let mut res = Json(search_data).into_response();
    res.extensions_mut().insert(log);
    res
}

struct ChannelWriter {
    tx: mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(CSV_CHUNK_BYTES),
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CSV_CHUNK_BYTES));
        self.tx
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client disconnected"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CSV_CHUNK_BYTES {
            self.flush_buf()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()
    }
}

pub async fn export(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    let (ids, search_meta, log) = search_ids(*EXPORT_LIMIT, query, state).await;
    let fname = format!(
        "{}_{}_{}.csv",
        search_meta.total, *EXPORT_LIMIT, search_meta.offset
    );

    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(CSV_CHANNEL_DEPTH);

    tokio::task::spawn_blocking(move || {
        let mut wtr = csv::Writer::from_writer(ChannelWriter::new(tx));

        let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = (|| {
            wtr.write_record([
                "id",
                "url",
                "case_id",
                "case_name",
                "court",
                "case_type",
                "procedure",
                "judgment_date",
                "public_date",
                "parties",
                "cause",
                "legal_basis",
                "full_text",
            ])?;
            wtr.flush()?;

            for id in ids {
                let Some(v) = db.get(id.to_be_bytes()).unwrap() else {
                    continue;
                };
                let (case, _): (Case, _) = bincode::decode_from_slice(&v, standard()).unwrap();
                let pc = ProcessedCase::new(case);
                let c = pc.case();
                let sid = HARSH_IDS.encode(&[id as u64]);
                let full_text = pc.full_text();
                wtr.write_record([
                    &sid,
                    &c.doc_id,
                    &c.case_id,
                    &c.case_name,
                    &c.court,
                    &c.case_type,
                    &c.procedure,
                    &c.judgment_date,
                    &c.public_date,
                    &c.parties,
                    &c.cause,
                    &c.legal_basis,
                    &full_text,
                ])?;
            }
            wtr.flush()?;
            Ok(())
        })();

        if let Err(e) = result {
            let _ = e;
        }
    });

    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename={fname}"),
        )
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap();
    res.extensions_mut().insert(log);
    res
}

pub struct ProcessedCase {
    case: Case,
}

impl ProcessedCase {
    pub fn new(mut case: Case) -> Self {
        case.parties = format_parties(&case.parties);
        case.legal_basis = format_parties(&case.legal_basis);
        Self { case }
    }

    pub fn case(&self) -> &Case {
        &self.case
    }

    pub fn raw_full_text(&self) -> &str {
        &self.case.full_text
    }

    pub fn full_text(&self) -> String {
        prepare_full_text(&self.case.full_text)
    }

    pub fn into_case(mut self) -> Case {
        self.case.full_text = prepare_full_text(&self.case.full_text);
        self.case
    }
}

#[derive(Serialize)]
pub struct CaseData {
    id: String,
    preview: String,
    doc_id: String,
    case_id: String,
    case_name: String,
    court: String,
    case_type: String,
    procedure: String,
    judgment_date: String,
    public_date: String,
    parties: String,
    cause: String,
    legal_basis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_text: Option<String>,
}

impl CaseData {
    pub fn from_processed(id: u32, pc: &ProcessedCase, include_full_text: bool) -> Self {
        let c = pc.case();
        Self {
            id: HARSH_IDS.encode(&[id as u64]),
            preview: preview_html(pc.raw_full_text()),
            doc_id: c.doc_id.clone(),
            case_id: c.case_id.clone(),
            case_name: c.case_name.clone(),
            court: c.court.clone(),
            case_type: c.case_type.clone(),
            procedure: c.procedure.clone(),
            judgment_date: c.judgment_date.clone(),
            public_date: c.public_date.clone(),
            parties: c.parties.clone(),
            cause: c.cause.clone(),
            legal_basis: c.legal_basis.clone(),
            full_text: include_full_text.then(|| pc.full_text()),
        }
    }
}

#[derive(Serialize)]
pub struct SearchData {
    search_meta: SearchMeta,
    cases: Vec<CaseData>,
}

pub async fn style() -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, "text/css"),
        (
            header::CACHE_CONTROL,
            "public, max-age=1209600, s-maxage=86400",
        ),
    ];

    (headers, include_str!("../static/style.css"))
}

pub async fn help() -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        (
            header::CACHE_CONTROL,
            "public, max-age=1209600, s-maxage=86400",
        ),
    ];

    (headers, include_bytes!("../static/help.txt").as_slice())
}

fn into_response<T: Template>(t: &T) -> Response<Body> {
    match t.render() {
        Ok(body) => Html(body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn format_parties(s: &str) -> String {
    s.trim_matches(',').replace(',', "，")
}

fn prepare_full_text(html: &str) -> String {
    if let Some(pos) = html.find("c_header")
        && let Some(start) = html[..pos].rfind('<')
    {
        mark_c_right_strict(&html[start..])
    } else {
        html.to_owned()
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn preview_html(html: &str) -> String {
    const PREVIEW_CHARS: usize = 240;
    const INITIAL_BYTES: usize = 4096;

    let mut end = html.len().min(INITIAL_BYTES);
    loop {
        end = floor_char_boundary(html, end);
        let text: String = remove_html_tags(&html[..end])
            .chars()
            .take(PREVIEW_CHARS)
            .collect();
        if text.chars().count() >= PREVIEW_CHARS || end == html.len() {
            return text;
        }
        end = (end * 2).min(html.len());
    }
}

fn mark_c_right_strict(html: &str) -> String {
    let document = scraper::Html::parse_document(html);
    let selector = scraper::Selector::parse("div").unwrap();

    let start_keywords = ["审判员", "审判长", "执行长"];
    let clerk_keyword = "书记员";

    let mut started = false;
    let mut in_clerk_block = false;

    let mut output = String::new();

    for div in document.select(&selector) {
        let raw_text: String = div.text().collect::<Vec<_>>().join("");
        let text = normalize_no_whitespace(&raw_text);

        let is_start = start_keywords.iter().any(|k| text.starts_with(k));
        let is_clerk = text.starts_with(clerk_keyword);

        if !started && is_start {
            started = true;
        }

        if started && is_clerk {
            in_clerk_block = true;
        }

        let should_mark = started && (!in_clerk_block || is_clerk);

        let mut div_html = div.html();

        if should_mark {
            let already_marked = div
                .value()
                .attr("class")
                .map(|c| c.split_whitespace().any(|x| x == "c_right"))
                .unwrap_or(false);

            if !already_marked {
                if div.value().attr("class").is_some() {
                    div_html = div_html.replacen("class=\"", "class=\"c_right ", 1);
                } else {
                    div_html = div_html.replacen("<div", "<div class=\"c_right\"", 1);
                }
            }
        }

        output.push_str(&div_html);
        output.push('\n');

        if in_clerk_block && !is_clerk {
            started = false;
            in_clerk_block = false;
        }
    }

    output
}

fn normalize_no_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}
