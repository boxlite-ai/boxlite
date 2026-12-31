use super::*;
use boxlite::runtime::advanced_options::NetworkRateLimit;

#[test]
fn network_rate_limit_setter_applies_positive_caps_and_clears() {
    unsafe {
        let advanced = new_test_advanced_options();
        let mut error = FFIError::default();

        assert_eq!(
            boxlite_advanced_options_set_network_rate_limit(
                advanced,
                &CNetworkRateLimit {
                    tx_kbps: 20_000,
                    rx_kbps: 0,
                },
                &mut error,
            ),
            BoxliteErrorCode::Ok
        );
        // A zero direction is "unset", not a cap of zero.
        assert_eq!(
            (*advanced).options.network_rate_limit,
            NetworkRateLimit {
                tx_kbps: Some(20_000),
                rx_kbps: None,
            }
        );

        assert_eq!(
            boxlite_advanced_options_set_network_rate_limit(advanced, ptr::null(), &mut error,),
            BoxliteErrorCode::Ok
        );
        assert!((*advanced).options.network_rate_limit.is_unlimited());

        // A null handle is refused rather than dereferenced.
        assert_eq!(
            boxlite_advanced_options_set_network_rate_limit(
                ptr::null_mut(),
                &CNetworkRateLimit::default(),
                &mut error,
            ),
            BoxliteErrorCode::InvalidArgument
        );
        boxlite_error_free(&mut error);
    }
}

#[test]
fn network_rate_limit_setter_rejects_caps_the_bridge_cannot_represent() {
    unsafe {
        let advanced = new_test_advanced_options();
        let mut error = FFIError::default();

        assert_eq!(
            boxlite_advanced_options_set_network_rate_limit(
                advanced,
                &CNetworkRateLimit {
                    tx_kbps: 20_000,
                    rx_kbps: 200_000,
                },
                &mut error,
            ),
            BoxliteErrorCode::Ok
        );
        assert_eq!(
            boxlite_advanced_options_set_network_rate_limit(
                advanced,
                &CNetworkRateLimit {
                    tx_kbps: u64::MAX,
                    rx_kbps: 0,
                },
                &mut error,
            ),
            BoxliteErrorCode::InvalidArgument
        );
        assert_eq!(error.code, BoxliteErrorCode::InvalidArgument);
        boxlite_error_free(&mut error);
        // The previous caps survive the failed setter.
        assert_eq!(
            (*advanced).options.network_rate_limit,
            NetworkRateLimit {
                tx_kbps: Some(20_000),
                rx_kbps: Some(200_000),
            }
        );
    }
}
