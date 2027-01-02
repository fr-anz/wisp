//! Only source literals in this module can opt out of error-reply redaction.
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SafeMessage(&'static str);

// No public constructor, String conversion, or error source: callers can only
// use these fixed values. The test table grows with every new safe message.
macro_rules! messages {
    ($($name:ident => $text:literal),+ $(,)?) => {
        impl SafeMessage {
            $(pub const $name: Self = Self($text);)+

            pub const ALL: &[Self] = &[$(Self::$name),+];
        }
    };
}

messages! {
    PASSWORD_CHECK_FAILED => "Wisp could not check the screen for password boxes. Run wisp doctor in a terminal before trying desktop control again.",
    PASSWORD_CHECK_INCOMPLETE => "Wisp could not check every window for password boxes. Close unresponsive apps or try again with fewer windows open.",
    SENSITIVE_FIELDS => "Wisp stopped because a password box or other sensitive field is open. Close it, then try desktop control again.",
    PASSWORD_WORKSPACE => "A password manager is open on this workspace. Close it or switch workspaces, then try again.",
    PASSWORD_MANAGER_BLOCKED => "Wisp cannot open a password manager. Open it yourself, then close it before using desktop control.",
    KEYRING_PROMPT => "Enter an API key or unlock the system keyring.",
    INVALID_API_KEY => "Invalid API key format. Enter the key without spaces or line breaks.",
    KEYRING_ACCESS => "Wisp could not open your system keyring (Secret Service). Unlock it, then try again.",
    KEYRING_SEARCH => "Wisp could not search your system keyring (Secret Service). Restart the keyring service, then try again.",
    KEYRING_MISSING_KEY => "No API key was found in your system keyring. Add the provider's API key to the keyring, then try again.",
    KEYRING_TIMEOUT => "Your system keyring (Secret Service) did not respond in time. Unlock it, then try again.",
    KEYRING_EMPTY_KEY => "The API key in your system keyring is empty. Save it again, then retry.",
    PROVIDER_REQUEST => "Wisp could not prepare the provider request. Check your provider settings in Provider & Models, then try again.",
    MASCOT_COLOR => "Use six hex digits for the mascot color, such as ff8a3d, or choose default.",
    CHECKSUM_TOOL => "Wisp could not run sha256sum to verify the speech files. Install GNU coreutils and try again.",
    VIRTUAL_KEYBOARD => "Wisp cannot use a virtual keyboard on this desktop. Run wisp doctor and check your desktop’s input support.",
    PIPEWIRE => "Wisp cannot load PipeWire for screen capture. Install the PipeWire runtime library and restart Wisp.",
    PROVIDER_CONFIG => "Wisp could not load provider.toml. Check the file and its permissions, then apply your provider settings again.",
    PROVIDER_URL => "The provider address is not supported. Use an HTTPS chat/completions URL, or HTTP on loopback, without credentials, query parameters or fragments.",
    PROVIDER_TOKEN_LIMIT => "The provider's response limit is invalid. Set max_tokens to a value from 1 to 1000000 in provider.toml.",
    PROVIDER_IMAGES => "This provider cannot receive screenshots. Enable Allow desktop images in Provider & Models for a model that supports images.",
    PROVIDER_LOGOUT => "This provider does not use ChatGPT sign-in. Switch providers in Provider & Models or move provider.toml aside and restart Wisp.",
    CHATGPT_TOKEN_BINDING => "ChatGPT sign-in could not verify the identity token. Run wisp login again.",
    CHATGPT_TOKEN_RESPONSE => "ChatGPT returned an unusable session token. Run wisp login again.",
    CHATGPT_MISSING_TOKEN => "ChatGPT sign-in did not return an identity token. Run wisp login again.",
    GEMINI_MISSING_KEY => "Wisp could not read GEMINI_API_KEY. Set it in wispd's environment, then restart wispd.",
    SHARING_LOST => "Screen sharing stopped working, so Wisp ended the task. Try again.",
    SAVE_SHARING_PERMISSION => "Wisp could not save GNOME's screen-sharing permission. Check that Wisp's state directory is writable, then try again.",
}

impl fmt::Display for SafeMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for SafeMessage {}
