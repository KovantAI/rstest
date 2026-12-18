use super::probe_command;

#[test]
fn probe_command_scrubs_the_remote_cache_token() {
    let cmd = probe_command(std::path::Path::new("python"));
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "RSTEST_CACHE_REMOTE_TOKEN" && v.is_none()),
        "interpreter probe inherits RSTEST_CACHE_REMOTE_TOKEN"
    );
}
