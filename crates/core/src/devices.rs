//! Matching a saved output with the outputs Windows currently reports.

use crate::settings::OutputBinding;

/// An audio output as reported by Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Endpoint ID string.
    pub id: String,
    /// Friendly name, such as "Casque (Realtek USB Audio)".
    pub name: String,
    /// Plugged in and enabled.
    pub active: bool,
    /// What kind of device plays the sound.
    pub kind: OutputKind,
}

/// The kind of device behind an output, which picks its icon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputKind {
    #[default]
    Speakers,
    Headphones,
    Headset,
    /// A screen or TV over HDMI or DisplayPort.
    Display,
}

impl OutputKind {
    /// From the endpoint's `EndpointFormFactor` value. Line outs, S/PDIF
    /// and unknown form factors count as speakers.
    pub fn from_form_factor(value: u32) -> Self {
        match value {
            3 => Self::Headphones,
            5 | 6 => Self::Headset,
            9 => Self::Display,
            _ => Self::Speakers,
        }
    }
}

/// Where a saved output stands among the current devices.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution<'a> {
    /// Same ID, active.
    Ready(&'a DeviceInfo),
    /// The saved ID is not active, but exactly one active output has the
    /// saved name. Windows gives an endpoint a new ID after a driver update
    /// or a new Bluetooth pairing, so this is treated as the same output.
    Moved(&'a DeviceInfo),
    /// Known but unplugged or disabled, or several active outputs share its
    /// name. The device with the saved ID, when Windows still lists it.
    Unavailable(Option<&'a DeviceInfo>),
    /// Windows no longer knows this output.
    Unknown,
}

/// Finds the device matching a saved output `(id, name)`.
pub fn resolve<'a>(id: &str, name: &str, devices: &'a [DeviceInfo]) -> Resolution<'a> {
    let by_id = devices.iter().find(|d| d.id == id);
    if let Some(device) = by_id.filter(|d| d.active) {
        return Resolution::Ready(device);
    }

    let mut same_name = devices.iter().filter(|d| d.active && d.id != id && d.name == name);
    match (same_name.next(), same_name.next()) {
        (Some(device), None) => Resolution::Moved(device),
        (Some(_), Some(_)) => Resolution::Unavailable(by_id),
        (None, _) if by_id.is_some() => Resolution::Unavailable(by_id),
        (None, _) => Resolution::Unknown,
    }
}

/// Index in `outputs` of the output after the default one, going round the
/// list and skipping the ones not connected, and those that are the default
/// device too. When the default output is not in the list, the first
/// connected one. The default one when no other is connected, `None` when
/// none is.
///
/// An unplugged output whose name a connected one of the list shares
/// counts as not connected: it would resolve to that one, and switching to
/// it would give it that one's ID.
pub fn next_output(outputs: &[OutputBinding], devices: &[DeviceInfo], default_id: Option<&str>) -> Option<usize> {
    let device = |output: &OutputBinding| match resolve(&output.id, &output.name, devices) {
        Resolution::Ready(device) => Some(device.id.as_str()),
        Resolution::Moved(device) if !outputs.iter().any(|o| o.id == device.id) => Some(device.id.as_str()),
        Resolution::Moved(_) | Resolution::Unavailable(_) | Resolution::Unknown => None,
    };
    let is_default = |output: &OutputBinding| device(output).is_some_and(|id| Some(id) == default_id);
    let current = outputs.iter().position(is_default);
    let start = current.map_or(0, |i| i + 1);
    (0..outputs.len())
        .map(|offset| (start + offset) % outputs.len())
        .find(|&i| device(&outputs[i]).is_some() && !is_default(&outputs[i]))
        .or(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, active: bool) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: name.into(),
            active,
            kind: OutputKind::Speakers,
        }
    }

    #[test]
    fn form_factor_picks_the_kind() {
        assert_eq!(OutputKind::from_form_factor(1), OutputKind::Speakers);
        assert_eq!(OutputKind::from_form_factor(3), OutputKind::Headphones);
        assert_eq!(OutputKind::from_form_factor(5), OutputKind::Headset);
        assert_eq!(OutputKind::from_form_factor(6), OutputKind::Headset);
        assert_eq!(OutputKind::from_form_factor(9), OutputKind::Display);
        assert_eq!(OutputKind::from_form_factor(8), OutputKind::Speakers);
        assert_eq!(OutputKind::from_form_factor(10), OutputKind::Speakers);
    }

    #[test]
    fn same_id_active_is_ready() {
        let devices = [device("a", "Casque", true)];
        assert_eq!(resolve("a", "Casque", &devices), Resolution::Ready(&devices[0]));
    }

    #[test]
    fn renamed_device_with_same_id_is_ready() {
        let devices = [device("a", "Casque renommé", true)];
        assert_eq!(resolve("a", "Casque", &devices), Resolution::Ready(&devices[0]));
    }

    #[test]
    fn new_id_with_same_name_is_moved() {
        let devices = [device("a", "Casque", false), device("b", "Casque", true)];
        assert_eq!(resolve("a", "Casque", &devices), Resolution::Moved(&devices[1]));
        assert_eq!(resolve("gone", "Casque", &devices), Resolution::Moved(&devices[1]));
    }

    #[test]
    fn ambiguous_name_is_not_guessed() {
        let devices = [device("b", "Casque", true), device("c", "Casque", true)];
        assert_eq!(resolve("a", "Casque", &devices), Resolution::Unavailable(None));

        let devices = [
            device("a", "Casque", false),
            device("b", "Casque", true),
            device("c", "Casque", true),
        ];
        assert_eq!(
            resolve("a", "Casque", &devices),
            Resolution::Unavailable(Some(&devices[0]))
        );
    }

    #[test]
    fn unplugged_device_is_unavailable() {
        let devices = [device("a", "Casque", false), device("b", "Haut-parleurs", true)];
        assert_eq!(
            resolve("a", "Casque", &devices),
            Resolution::Unavailable(Some(&devices[0]))
        );
    }

    #[test]
    fn forgotten_device_is_unknown() {
        let devices = [device("b", "Haut-parleurs", true)];
        assert_eq!(resolve("a", "Casque", &devices), Resolution::Unknown);
    }

    fn saved(id: &str, name: &str) -> OutputBinding {
        OutputBinding {
            id: id.into(),
            name: name.into(),
            hotkey: None,
            communications: false,
        }
    }

    #[test]
    fn next_output_goes_round_the_connected_ones() {
        let outputs = [saved("a", "Casque"), saved("b", "Écran"), saved("c", "Haut-parleurs")];
        let devices = [
            device("a", "Casque", true),
            device("b", "Écran", false),
            device("c", "Haut-parleurs", true),
        ];
        assert_eq!(next_output(&outputs, &devices, Some("a")), Some(2));
        assert_eq!(next_output(&outputs, &devices, Some("c")), Some(0));
    }

    #[test]
    fn next_output_starts_at_the_first_when_the_default_is_not_listed() {
        let outputs = [saved("a", "Casque"), saved("b", "Écran")];
        let devices = [
            device("a", "Casque", true),
            device("b", "Écran", true),
            device("z", "Autre", true),
        ];
        assert_eq!(next_output(&outputs, &devices, Some("z")), Some(0));
        assert_eq!(next_output(&outputs, &devices, None), Some(0));
    }

    #[test]
    fn next_output_follows_a_moved_output() {
        let outputs = [saved("a", "Casque"), saved("old", "Écran")];
        let devices = [device("a", "Casque", true), device("new", "Écran", true)];
        assert_eq!(next_output(&outputs, &devices, Some("new")), Some(0));
        assert_eq!(next_output(&outputs, &devices, Some("a")), Some(1));
    }

    #[test]
    fn next_output_skips_an_unplugged_twin_of_the_default() {
        let outputs = [saved("a", "Casque"), saved("b", "Casque"), saved("c", "Haut-parleurs")];
        let devices = [
            device("a", "Casque", true),
            device("b", "Casque", false),
            device("c", "Haut-parleurs", true),
        ];
        assert_eq!(next_output(&outputs, &devices, Some("a")), Some(2));
    }

    #[test]
    fn next_output_skips_an_unplugged_twin_of_another_listed_output() {
        let outputs = [saved("b", "Casque"), saved("a", "Casque"), saved("c", "Haut-parleurs")];
        let devices = [
            device("a", "Casque", true),
            device("b", "Casque", false),
            device("c", "Haut-parleurs", true),
        ];
        assert_eq!(next_output(&outputs, &devices, Some("c")), Some(1));
        assert_eq!(next_output(&outputs, &devices, Some("a")), Some(2));
    }

    #[test]
    fn next_output_stays_on_the_only_connected_one() {
        let outputs = [saved("a", "Casque"), saved("b", "Écran")];
        let devices = [device("a", "Casque", true)];
        assert_eq!(next_output(&outputs, &devices, Some("a")), Some(0));
        assert_eq!(next_output(&outputs, &[], Some("a")), None);
        assert_eq!(next_output(&[], &devices, Some("a")), None);
    }
}
