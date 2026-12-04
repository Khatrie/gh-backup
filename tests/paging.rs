//! Lists with several pages: when the server says how many pages there are,
//! the rest are fetched at the same time and still come back in order.

use gh_backup::github::GitHub;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn pages_are_fetched_in_parallel_and_kept_in_order() {
    let srv = MockServer::start().await;
    let base = srv.uri();
    let link = |p: usize| {
        let mut parts = Vec::new();
        if p < 5 {
            parts.push(format!(
                "<{base}/items?per_page=100&limit=50&page={}>; rel=\"next\"",
                p + 1
            ));
        }
        parts.push(format!(
            "<{base}/items?per_page=100&limit=50&page=5>; rel=\"last\""
        ));
        parts.join(",")
    };
    // Page 1 has no page= in the request; the others do.
    Mock::given(method("GET"))
        .and(path("/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([1, 2]))
                .insert_header("link", link(1).as_str()),
        )
        .with_priority(10)
        .mount(&srv)
        .await;
    for p in 2..=5usize {
        Mock::given(method("GET"))
            .and(path("/items"))
            .and(query_param("page", p.to_string()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([p * 10, p * 10 + 1]))
                    .insert_header("link", link(p).as_str())
                    // Later pages answer faster, so arrival order is reversed.
                    .set_delay(std::time::Duration::from_millis(250 - 50 * p as u64)),
            )
            .with_priority(1)
            .expect(1)
            .mount(&srv)
            .await;
    }
    let api = GitHub::with_api_base(None, &base).unwrap().with_parallel(8);
    let mut calls = Vec::new();
    let t = std::time::Instant::now();
    let items = api
        .get_all_with_progress("/items", &mut |done, last, _| calls.push((done, last)))
        .await
        .unwrap();
    assert_eq!(
        items,
        json!([1, 2, 20, 21, 30, 31, 40, 41, 50, 51])
            .as_array()
            .unwrap()
            .clone()
    );
    assert_eq!(calls.last(), Some(&(5, Some(5))));
    // One after another would take 150+100+50+0 = 300 ms of delays alone.
    assert!(
        t.elapsed() < std::time::Duration::from_millis(280),
        "{:?}",
        t.elapsed()
    );
}
