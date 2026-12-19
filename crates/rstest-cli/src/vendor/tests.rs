use super::verify_command;

#[test]
fn verify_command_scrubs_the_remote_cache_token() {
    let cmd = verify_command(std::path::Path::new("python"));
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "RSTEST_CACHE_REMOTE_TOKEN" && v.is_none()),
        "verify-vendor inherits RSTEST_CACHE_REMOTE_TOKEN"
    );
}
