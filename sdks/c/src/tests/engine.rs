use super::*;
use boxlite::VmmKind;

#[test]
fn engine_setter_accepts_selectable_values_resets_and_preserves_on_error() {
    unsafe {
        let advanced = new_test_advanced_options();
        let mut error = FFIError::default();

        assert_eq!((*advanced).options.engine, None);

        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"native".as_ptr(), &mut error),
            BoxliteErrorCode::Ok
        );
        assert_eq!((*advanced).options.engine, Some(VmmKind::Native));

        // Invalid values fail closed and preserve the previous selection.
        for invalid in [
            c"firecracker".as_ptr(),
            c"NATIVE".as_ptr(),
            c"unknown".as_ptr(),
            c"native\xff".as_ptr(),
        ] {
            assert_eq!(
                boxlite_advanced_options_set_engine(advanced, invalid, &mut error),
                BoxliteErrorCode::InvalidArgument
            );
            assert_eq!(error.code, BoxliteErrorCode::InvalidArgument);
            assert!(!error.message.is_null());
            boxlite_error_free(&mut error);
            assert_eq!((*advanced).options.engine, Some(VmmKind::Native));
        }

        // Null out_error is tolerated on failure.
        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"bogus".as_ptr(), ptr::null_mut()),
            BoxliteErrorCode::InvalidArgument
        );
        assert_eq!((*advanced).options.engine, Some(VmmKind::Native));

        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"libkrun".as_ptr(), &mut error),
            BoxliteErrorCode::Ok
        );
        assert_eq!((*advanced).options.engine, Some(VmmKind::Libkrun));

        // Empty string resets to default (None).
        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"".as_ptr(), &mut error),
            BoxliteErrorCode::Ok
        );
        assert_eq!((*advanced).options.engine, None);

        // Set again, then verify NULL resets to default (None).
        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"native".as_ptr(), &mut error),
            BoxliteErrorCode::Ok
        );
        assert_eq!((*advanced).options.engine, Some(VmmKind::Native));
        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, ptr::null(), &mut error),
            BoxliteErrorCode::Ok
        );
        assert_eq!((*advanced).options.engine, None);

        // Null handle is rejected.
        assert_eq!(
            boxlite_advanced_options_set_engine(ptr::null_mut(), c"native".as_ptr(), &mut error),
            BoxliteErrorCode::InvalidArgument
        );
        assert_eq!(error.code, BoxliteErrorCode::InvalidArgument);
        boxlite_error_free(&mut error);

        boxlite_advanced_options_free(advanced);
    }
}

#[test]
fn set_advanced_applies_engine_and_rejects_checkpoint_combination() {
    unsafe {
        let advanced = new_test_advanced_options();
        let mut error = FFIError::default();
        assert_eq!(
            boxlite_advanced_options_set_engine(advanced, c"native".as_ptr(), &mut error),
            BoxliteErrorCode::Ok
        );

        let opts = new_test_options();
        boxlite_options_set_advanced(opts, advanced);
        assert_eq!((*opts).options.advanced.engine, Some(VmmKind::Native));

        // Combining with checkpoint is rejected by validate_checkpoint in either order.
        boxlite_options_set_checkpoint(opts, c"base".as_ptr());
        let err = (*opts)
            .validate_checkpoint()
            .expect_err("checkpoint + advanced.engine must be rejected");
        assert_eq!(error_to_code(&err), BoxliteErrorCode::InvalidArgument);

        // Even if checkpoint_override were false, non-empty advanced.engine is rejected.
        (*opts).checkpoint_override = false;
        let err = (*opts)
            .validate_checkpoint()
            .expect_err("non-empty advanced.engine must be rejected with checkpoint");
        assert_eq!(error_to_code(&err), BoxliteErrorCode::InvalidArgument);

        boxlite_advanced_options_free(advanced);
        boxlite_options_free(opts);
    }
}
