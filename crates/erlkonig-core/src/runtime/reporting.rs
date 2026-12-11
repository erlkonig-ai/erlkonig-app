//! Keep reporting on its cadence while a separately scheduled step is pending.
use super::*;

pub(super) async fn during<T>(
    work: impl std::future::Future<Output = T>,
    mut report: impl FnMut() -> Instant,
) -> T {
    tokio::pin!(work);
    let mut next = report();
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(next.into()) => next = report(),
            value = &mut work => return value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_discovery_still_reports_before_it_is_released() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (release, held) = tokio::sync::oneshot::channel();
        let mut release = Some(release);
        let mut reports = 0;
        runtime.block_on(async {
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                during(async { held.await.unwrap() }, || {
                    reports += 1;
                    if reports == 3 {
                        release.take().unwrap().send(()).unwrap();
                    }
                    Instant::now() + Duration::from_millis(10)
                }),
            )
            .await;
            assert!(
                result.is_ok(),
                "reporting stopped while the work was pending"
            );
        });
        assert_eq!(reports, 3);
    }
}
