//! Keeping a closed window's GPU device for the next window.
//!
//! NVIDIA's Vulkan driver now and then never returns from destroying a
//! device. Doing that on a thread of its own ([`crate::device_release`])
//! keeps the window host alive, but not the next window: the Vulkan loader
//! holds one lock for the whole process while a device is destroyed, and
//! asking for adapters or a new device waits for the same lock. So on that
//! driver a device is not destroyed at all: it stays, without the window's
//! resources, and the next window on the same adapter takes it. The hang has
//! been met on Linux only; elsewhere a closed window gives its device back.

use crate::platform::HostOs;

/// What a device was made for; a window takes one made for just the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceKind {
    pub(crate) adapter: wgpu::AdapterInfo,
    pub(crate) features: wgpu::Features,
}

impl DeviceKind {
    pub(crate) fn of(device: &wgpu::Device) -> Self {
        Self {
            adapter: device.adapter_info(),
            features: device.features(),
        }
    }

    /// Whether this adapter's driver on `os` may hang destroying a device.
    pub(crate) fn may_hang_when_destroyed(&self, os: HostOs) -> bool {
        const NVIDIA: u32 = 0x10DE;
        os == HostOs::Linux
            && self.adapter.backend == wgpu::Backend::Vulkan
            && self.adapter.vendor == NVIDIA
    }
}

/// The devices no window uses now: at most one of a kind, as a window takes
/// the one there is before it makes another.
#[derive(Debug)]
pub(crate) struct KeptDevices<T> {
    devices: Vec<(DeviceKind, T)>,
}

impl<T> Default for KeptDevices<T> {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
        }
    }
}

impl<T> KeptDevices<T> {
    pub(crate) fn keep(&mut self, kind: DeviceKind, device: T) {
        self.devices.push((kind, device));
    }

    /// The kept device of this kind, for a window to use.
    pub(crate) fn take(&mut self, kind: &DeviceKind) -> Option<T> {
        let at = self.devices.iter().position(|(kept, _)| kept == kind)?;
        Some(self.devices.swap_remove(at).1)
    }

    /// Take out the devices that are of no more use.
    pub(crate) fn take_unusable(&mut self, usable: impl Fn(&T) -> bool) -> Vec<T> {
        self.devices
            .extract_if(.., |(_, device)| !usable(device))
            .map(|(_, device)| device)
            .collect()
    }
}

impl<T> Drop for KeptDevices<T> {
    /// The process is ending, and the system takes back what the devices
    /// hold; destroying them could keep it from ending.
    fn drop(&mut self) {
        std::mem::forget(std::mem::take(&mut self.devices));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(vendor: u32, backend: wgpu::Backend, features: wgpu::Features) -> DeviceKind {
        let mut adapter = wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, backend);
        adapter.vendor = vendor;
        DeviceKind { adapter, features }
    }

    /// A device that must not be destroyed.
    #[derive(Debug)]
    struct Hangs;

    impl Drop for Hangs {
        fn drop(&mut self) {
            panic!("the device was destroyed");
        }
    }

    #[test]
    fn only_nvidias_vulkan_devices_on_linux_are_kept() {
        let none = wgpu::Features::empty();
        let nvidia = kind(0x10DE, wgpu::Backend::Vulkan, none);
        assert!(nvidia.may_hang_when_destroyed(HostOs::Linux));
        assert!(!nvidia.may_hang_when_destroyed(HostOs::Windows));
        assert!(!nvidia.may_hang_when_destroyed(HostOs::MacOs));
        for other in [
            kind(0x10DE, wgpu::Backend::Dx12, none),
            kind(0x1002, wgpu::Backend::Vulkan, none),
        ] {
            assert!(!other.may_hang_when_destroyed(HostOs::Linux));
        }
    }

    #[test]
    fn a_window_takes_only_a_device_made_for_the_same() {
        let plain = kind(0x10DE, wgpu::Backend::Vulkan, wgpu::Features::empty());
        let timed = kind(
            0x10DE,
            wgpu::Backend::Vulkan,
            wgpu::Features::TIMESTAMP_QUERY,
        );
        let mut kept = KeptDevices::default();
        kept.keep(plain.clone(), 1);
        assert_eq!(kept.take(&timed), None);
        assert_eq!(kept.take(&plain), Some(1));
        assert_eq!(kept.take(&plain), None, "in use by the window now");
    }

    #[test]
    fn a_lost_device_is_taken_out_and_the_others_stay() {
        let plain = kind(0x10DE, wgpu::Backend::Vulkan, wgpu::Features::empty());
        let mut kept = KeptDevices::default();
        kept.keep(plain.clone(), 1);
        kept.keep(plain.clone(), 2);
        assert_eq!(kept.take_unusable(|&device| device != 1), [1]);
        assert_eq!(kept.take(&plain), Some(2));
    }

    #[test]
    fn the_end_of_the_host_does_not_destroy_a_kept_device() {
        let mut kept = KeptDevices::default();
        kept.keep(
            kind(0x10DE, wgpu::Backend::Vulkan, wgpu::Features::empty()),
            Hangs,
        );
        drop(kept);
    }
}
