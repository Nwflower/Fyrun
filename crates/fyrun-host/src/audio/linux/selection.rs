use std::ffi::OsStr;

pub fn prefer_pipewire(setting: Option<&OsStr>) -> bool {
    setting != Some(OsStr::new("alsa"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_pipewire_unless_alsa_is_selected() {
        assert!(!prefer_pipewire(Some("alsa".as_ref())));
        assert!(prefer_pipewire(None));
        assert!(prefer_pipewire(Some("pipewire".as_ref())));
    }
}
