use super::import_fix;

#[test]
fn import_fix_finds_helpers_through_the_bound_name() {
    let text = "import xdist.plugin as xp\nxp.get_xdist_worker_id(r)\n";
    assert!(import_fix("import xdist.plugin as xp", text).contains("worker_id"));
    let text = "import os, xdist\nxdist.is_xdist_controller(c)\n";
    assert!(import_fix("import os, xdist", text).contains("is_xdist_controller"));
    // Plain module, no helper: the generic advice.
    assert!(import_fix("import xdist", "import xdist\n").contains("testrun_uid"));
    // Other internals name their module.
    let fix = import_fix(
        "from xdist.scheduler import LoadScheduling",
        "from xdist.scheduler import LoadScheduling\n",
    );
    assert!(fix.contains("`xdist.scheduler`"), "{fix}");
    assert!(!fix.contains("is_xdist_worker"));
}
