//! The sign beside the text cursor is turned off for this app only (#405). The
//! value is a registered default: nothing is written to the user's settings, and
//! a value that the user set, or one in the argument domain, stays above it.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSArgumentDomain, NSDictionary, NSNumber, NSProcessInfo, NSString, NSUserDefaults,
};
use rusterm::input_sign::turn_off_for_this_app;

/// The key that macOS reads for the sign beside the cursor.
const KEY: &str = "TSMLanguageIndicatorEnabled";

/// Whether the persistent domain of `name` holds the key.
fn in_persistent(name: &NSString) -> bool {
    let key = NSString::from_str(KEY);
    NSUserDefaults::standardUserDefaults()
        .persistentDomainForName(name)
        .is_some_and(|domain| domain.objectForKey(&key).is_some())
}

/// The argument domain with the key set to `value`, as a process argument would.
fn argument_domain(value: bool) -> Retained<NSDictionary<NSString, AnyObject>> {
    let key = NSString::from_str(KEY);
    let number = NSNumber::numberWithBool(value);
    let object: &AnyObject = &number;
    NSDictionary::from_slices(&[&*key], &[object])
}

// One test: the steps share the process-wide defaults, so they run in order.
#[test]
fn the_sign_is_off_as_a_registered_default_and_nothing_is_written() {
    let process = NSProcessInfo::processInfo().processName();
    let key = NSString::from_str(KEY);
    let defaults = NSUserDefaults::standardUserDefaults();
    let argument: &NSString = unsafe { NSArgumentDomain };

    // Nothing is set before the call. Without the registration the key is
    // missing, and `boolForKey` would still say false: that is why the value
    // is checked with `objectForKey` too.
    assert!(!in_persistent(&process));
    assert!(defaults.objectForKey(&key).is_none());

    turn_off_for_this_app();

    assert!(
        defaults.objectForKey(&key).is_some(),
        "the value is registered"
    );
    assert!(!defaults.boolForKey(&key), "the sign is off");
    assert!(
        !in_persistent(&process),
        "a registered default is not written to disk"
    );

    // A value in a stronger domain stays above the registered one.
    unsafe { defaults.setVolatileDomain_forName(&argument_domain(true), argument) };
    turn_off_for_this_app();
    assert!(defaults.boolForKey(&key), "the argument domain wins");
    let empty: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_slices::<NSString>(&[], &[]);
    unsafe { defaults.setVolatileDomain_forName(&empty, argument) };
    assert!(!defaults.boolForKey(&key), "back to the registered default");
    assert!(!in_persistent(&process));
}

#[test]
fn run_gui_turns_the_sign_off_before_the_window_starts() {
    let main = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
        .expect("src/main.rs");
    let start = main.find("fn run_gui(").expect("run_gui");
    let body = &main[start..];
    let call = body
        .find("input_sign::turn_off_for_this_app()")
        .expect("run_gui calls it");
    let window = body
        .find("run_with_host_config")
        .expect("run_gui opens the window");
    assert!(
        call < window,
        "the call must come before the window starts, not after"
    );
}
