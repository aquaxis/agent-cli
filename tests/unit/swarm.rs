use super::*;

fn limits(max_children: u32, max_depth: u32) -> SpawnLimits {
    SpawnLimits {
        max_children,
        max_depth,
        exit_when_idle: true,
    }
}

#[test]
fn under_both_limits_is_allowed() {
    assert_eq!(spawn_allowance(0, 0, limits(4, 2)), Allowance::Allowed);
    assert_eq!(spawn_allowance(3, 1, limits(4, 2)), Allowance::Allowed);
}

#[test]
fn the_child_limit_binds_at_the_limit_not_past_it() {
    // 4 live children against a limit of 4: the next one would be the 5th.
    let denied = spawn_allowance(4, 0, limits(4, 2));
    match denied {
        Allowance::Denied(why) => {
            assert!(why.contains("child limit reached"), "{why}");
            assert!(
                why.contains('4'),
                "the limit and the count are named: {why}"
            );
            assert!(why.contains("stop_agent"), "it says what would help: {why}");
        }
        Allowance::Allowed => panic!("4 children against a limit of 4 must be denied"),
    }
    // Past the limit denies too, reporting the real count.
    match spawn_allowance(5, 0, limits(4, 2)) {
        Allowance::Denied(why) => assert!(why.contains("5 live child agent(s)"), "{why}"),
        Allowance::Allowed => panic!("past the limit must be denied"),
    }
}

#[test]
fn the_depth_limit_stops_an_agent_that_is_deep_enough() {
    assert_eq!(spawn_allowance(0, 1, limits(4, 2)), Allowance::Allowed);
    match spawn_allowance(0, 2, limits(4, 2)) {
        Allowance::Denied(why) => {
            assert!(why.contains("depth limit reached"), "{why}");
            assert!(
                why.contains("depth 2"),
                "the agent's own depth is named: {why}"
            );
        }
        Allowance::Allowed => panic!("an agent at the depth limit must be denied"),
    }
}

#[test]
fn depth_is_reported_when_both_limits_are_exceeded() {
    // Stopping children would not help here, so depth is the useful answer.
    match spawn_allowance(9, 9, limits(4, 2)) {
        Allowance::Denied(why) => assert!(why.contains("depth limit reached"), "{why}"),
        Allowance::Allowed => panic!("must be denied"),
    }
}

#[test]
fn zero_switches_autonomous_spawning_off() {
    match spawn_allowance(0, 0, limits(0, 5)) {
        Allowance::Denied(why) => assert!(why.contains("spawning is disabled"), "{why}"),
        Allowance::Allowed => panic!("max_children = 0 must deny"),
    }
    // max_depth = 0 denies too: the root itself is already at the limit.
    match spawn_allowance(0, 0, limits(4, 0)) {
        Allowance::Denied(why) => assert!(why.contains("depth limit reached"), "{why}"),
        Allowance::Allowed => panic!("max_depth = 0 must deny"),
    }
}

#[test]
fn the_limits_come_from_the_config_section() {
    let cfg = SpawnConfig {
        max_children: 2,
        max_depth: 1,
        exit_when_idle: true,
    };
    let limits = SpawnLimits::from(&cfg);
    assert_eq!(limits.max_children, 2);
    assert_eq!(limits.max_depth, 1);
    assert_eq!(spawn_allowance(1, 0, limits), Allowance::Allowed);
    assert!(matches!(
        spawn_allowance(2, 0, limits),
        Allowance::Denied(_)
    ));
    assert!(matches!(
        spawn_allowance(0, 1, limits),
        Allowance::Denied(_)
    ));
}
