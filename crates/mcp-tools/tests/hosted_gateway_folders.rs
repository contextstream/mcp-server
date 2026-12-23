//! A hosted gateway answers for a caller's folder the same whether or not a folder of that name
//! is on its own disk. In a binary of its own: the policy is one flag for the whole process.

use mcp_client::checkout_snapshot::{CheckoutSnapshot, SnapshotError};

#[tokio::test]
async fn a_snapshot_is_refused_before_the_folder_is_looked_at() {
    mcp_client::set_local_files_denied(true);
    let here = tempfile::tempdir().unwrap();
    let missing = here.path().join("missing");
    for folder in [here.path(), missing.as_path()] {
        let error = CheckoutSnapshot::begin(folder).await.unwrap_err();
        assert!(matches!(error, SnapshotError::Refused(_)), "{error:?}");
    }
    assert!(!mcp_client::local_folder_exists(here.path()));
}
