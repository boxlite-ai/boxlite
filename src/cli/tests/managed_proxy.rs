//! An explicit Cloud binding must never degrade to ordinary creation.

mod common;

use boxlite::{
    BoxOptions, BoxliteOptions, BoxliteRestOptions, BoxliteRuntime, ManagedCreateAdmission,
};
use boxlite_test_utils::home::PerTestBoxHome;
use common::serve::ServeChild;

async fn check_cloud_boundary(runtime: &BoxliteRuntime) {
    assert!(runtime.list_info().await.unwrap().is_empty());
    let result = runtime
        .create_with_managed_outbound_proxy(BoxOptions::default(), None, Some("office"))
        .await;
    let failure = result
        .err()
        .expect("a local backend cannot resolve an organization proxy");
    assert_eq!(failure.admission, ManagedCreateAdmission::Rejected);
    assert!(failure.box_id.is_none());
    assert!(runtime.list_info().await.unwrap().is_empty());
}

#[tokio::test]
async fn managed_proxy_requires_cloud_embedded() {
    let home = PerTestBoxHome::isolated();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        ..Default::default()
    })
    .unwrap();
    check_cloud_boundary(&runtime).await;
    runtime.shutdown(None).await.unwrap();
}

#[tokio::test]
async fn managed_proxy_requires_cloud_serve() {
    let serve = ServeChild::start();
    let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new(serve.url())).unwrap();
    check_cloud_boundary(&runtime).await;
}
