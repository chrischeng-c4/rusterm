//! Turns off the sign that macOS shows beside the text cursor for this app
//! (the input source, Caps Lock), #405. The reason and the way back are in
//! `docs/terminal-input-and-rendering.md`.

use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSUserDefaults};

/// The key that macOS reads for that sign.
const KEY: &str = "TSMLanguageIndicatorEnabled";

/// Registers the key as `false` for this app, before its window starts.
///
/// Why: since macOS 14 the window closes that sign inside the first key press
/// after a change of the input source, and waits 0.3 to 0.5 s for the window
/// server. A registered default is the lowest rank a value can have: nothing is
/// written to disk, and a value that the user set for the app or for the whole
/// Mac still wins over it. The menu bar keeps the input source.
pub fn turn_off_for_this_app() {
    autoreleasepool(|_| {
        let key = NSString::from_str(KEY);
        let off = NSNumber::numberWithBool(false);
        let value: &AnyObject = &off;
        let registration = NSDictionary::from_slices(&[&*key], &[value]);
        // SAFETY: the dictionary has a string key and a boolean value.
        unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&registration) };
    });
}
