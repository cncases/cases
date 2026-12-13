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
use harsh::Harsh;
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use tantivy::{
    DocAddress, Score, TantivyDocument,
    collector::{Count, TopDocs},
    schema::Value,
};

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
        let (mut case, _): (Case, _) = bincode::decode_from_slice(&v, standard()).unwrap();
        case.parties = case.parties.trim_matches(',').replace(',', "，");
        case.legal_basis = case.legal_basis.trim_matches(',').replace(',', "，");
        if let Some(pos) = case.full_text.find(r#"c_header"#)
            && let Some(start) = case.full_text[..pos].rfind("<")
        {
            case.full_text = case.full_text[start..].to_owned();
            case.full_text = mark_c_right_strict(&case.full_text);
        }

        let case = CasePage { case };
        return into_response(&case);
    }
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

#[derive(Debug, Deserialize)]
pub struct QuerySearch {
    search: Option<String>,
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
    search: String,
    total: usize,
}

async fn search_cases(
    limit: usize,
    Query(input): Query<QuerySearch>,
    State(state): State<AppState>,
) -> (Vec<CaseData>, SearchMeta, RequestLog) {
    let mut offset = input.offset.unwrap_or_default();
    if offset > *MAX_RESULTS {
        offset = *MAX_RESULTS
    }
    let search = input.search.unwrap_or_default();
    let log_keywords = search.clone();

    let mut ids: IndexSet<u32> = IndexSet::with_capacity(20);
    let mut total = 0;
    if !search.trim().is_empty() {
        let search = fast2s::convert(&search);
        let (query, _) = state.searcher.query_parser.parse_query_lenient(&search);
        let searcher = state.searcher.reader.searcher();
        total = searcher.search(&query, &Count).unwrap();

        let top_docs: Vec<(Score, DocAddress)> = searcher
            .search(
                &query,
                &TopDocs::with_limit(limit)
                    .and_offset(offset)
                    .order_by_score(),
            )
            .unwrap_or_default();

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

    let mut cases = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(v) = state.db.get(id.to_be_bytes()).unwrap() {
            let (case, _): (Case, _) = bincode::decode_from_slice(&v, standard()).unwrap();
            let preview = remove_html_tags(&case.full_text)
                .chars()
                .take(240)
                .collect();
            let sid = HARSH_IDS.encode(&[id as u64]);
            let case_data = CaseData {
                id: sid,
                preview,
                doc_id: case.doc_id,
                case_id: case.case_id,
                case_name: case.case_name,
                court: case.court,
                case_type: case.case_type,
                procedure: case.procedure,
                judgment_date: case.judgment_date,
                public_date: case.public_date,
                parties: case.parties,
                cause: case.cause,
                legal_basis: case.legal_basis,
            };
            cases.push(case_data);
        }
    }

    let search_meta = SearchMeta {
        offset,
        search,
        total,
    };

    let log = RequestLog {
        keywords: log_keywords,
        total,
        offset,
        limit,
    };

    (cases, search_meta, log)
}

pub async fn search(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let (cases, search_meta, log) = search_cases(20, query, state).await;
    let body = SearchPage { search_meta, cases };
    let mut res = into_response(&body);
    res.extensions_mut().insert(log);
    res
}

pub async fn api_search(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let (cases, search_meta, log) = search_cases(20, query, state).await;
    let search_data = SearchData { search_meta, cases };
    let mut res = Json(search_data).into_response();
    res.extensions_mut().insert(log);
    res
}

pub async fn export(query: Query<QuerySearch>, state: State<AppState>) -> impl IntoResponse {
    let (cases, search_meta, log) = search_cases(*EXPORT_LIMIT, query, state).await;
    let fname = format!(
        "{}_{}_{}_{}.csv",
        search_meta.search, search_meta.total, *EXPORT_LIMIT, search_meta.offset
    );
    let body = Vec::new();
    let mut wtr = csv::Writer::from_writer(body);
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
    ])
    .unwrap();
    for case in &cases {
        wtr.write_record([
            &case.id.to_string(),
            &case.doc_id,
            &case.case_id,
            &case.case_name,
            &case.court,
            &case.case_type,
            &case.procedure,
            &case.judgment_date,
            &case.public_date,
            &case.parties.trim_matches(',').replace(',', "，"),
            &case.cause,
            &case.legal_basis.trim_matches(',').replace(',', "，"),
        ])
        .unwrap();
    }
    wtr.flush().unwrap();

    let headers = [
        (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
        (
            header::CONTENT_DISPOSITION,
            &format!("attachment; filename={fname}"),
        ),
    ];
    let mut res = (headers, wtr.into_inner().unwrap()).into_response();
    res.extensions_mut().insert(log);
    res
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
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '　')
        .collect()
}
