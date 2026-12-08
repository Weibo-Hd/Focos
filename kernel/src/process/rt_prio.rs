//! 目标任务的实时调度优先级限制。
use super::error::{EPERM, Result};

pub(super) fn check_rt_prio_limit(
    target_policy: i32,
    target_priority: i32,
    rlim_rtprio: usize,
    policy: i32,
    priority: i32,
) -> Result<()> {
    if (policy != target_policy && rlim_rtprio == 0)
        || (priority > target_priority && priority as usize > rlim_rtprio)
    {
        return Err(EPERM);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EPERM, check_rt_prio_limit};
    use crate::sched::{SCHED_FIFO, SCHED_NORMAL, SCHED_RR};

    #[test]
    fn entering_rt_policy_respects_soft_limit() {
        for policy in [SCHED_FIFO, SCHED_RR] {
            assert_eq!(
                check_rt_prio_limit(SCHED_NORMAL, 0, 0, policy, 1),
                Err(EPERM)
            );
            for limit in [5, 20] {
                assert_eq!(
                    check_rt_prio_limit(SCHED_NORMAL, 0, limit, policy, limit as i32),
                    Ok(())
                );
                assert_eq!(
                    check_rt_prio_limit(SCHED_NORMAL, 0, limit, policy, limit as i32 + 1),
                    Err(EPERM)
                );
            }
        }
    }

    #[test]
    fn rt_keep_downgrade_and_switch_with_lowered_positive_limit() {
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 20, 5, SCHED_FIFO, 20),
            Ok(())
        );
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 20, 5, SCHED_FIFO, 15),
            Ok(())
        );
        assert_eq!(check_rt_prio_limit(SCHED_FIFO, 20, 5, SCHED_RR, 15), Ok(()));
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 20, 5, SCHED_FIFO, 21),
            Err(EPERM)
        );
    }

    #[test]
    fn rt_keep_and_downgrade_with_zero_limit() {
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 10, 0, SCHED_FIFO, 10),
            Ok(())
        );
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 10, 0, SCHED_FIFO, 8),
            Ok(())
        );
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 10, 0, SCHED_RR, 8),
            Err(EPERM)
        );
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 10, 0, SCHED_FIFO, 11),
            Err(EPERM)
        );
        assert_eq!(
            check_rt_prio_limit(SCHED_FIFO, 8, 0, SCHED_FIFO, 9),
            Err(EPERM)
        );
    }
}
