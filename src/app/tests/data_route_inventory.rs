use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use tower::ServiceExt;

use crate::{EdgeConfig, EdgeState};

use super::super::{data_route_inventory, data_router};

#[tokio::test]
async fn shared_path_inventory_contains_each_registered_method() {
    let state = EdgeState::new(EdgeConfig::from_env().expect("edge config"));
    let router: Router = data_router().with_state(state);
    let path = "/v1/memories";
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri(path)
                .body(Body::empty())
                .expect("OPTIONS request"),
        )
        .await
        .expect("router response");

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let allow = response.headers()[header::ALLOW]
        .to_str()
        .expect("Allow header");
    let mut mounted: Vec<_> = allow.split(',').collect();
    assert!(mounted.contains(&"HEAD"));
    mounted.retain(|method| *method != "HEAD");
    mounted.sort_unstable();

    let mut registered: Vec<_> = data_route_inventory()
        .iter()
        .filter(|(_, template)| *template == path)
        .map(|(method, _)| method.as_str())
        .collect();
    registered.sort_unstable();
    assert_eq!(mounted, ["DELETE", "GET", "POST"]);
    assert_eq!(registered, mounted);
}
