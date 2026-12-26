// Shared vocabulary for the independent network channels shown by `net` and
// summarized on host headings. Channels have separate LaunchAgents, wrappers,
// remote ports and health, so every action and selection names one channel.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NetChannel {
    /// Reverse tunnel to the Mac HTTP proxy (`proxy_on` helpers on remote).
    Proxy,
    /// Reverse tunnel to a Magpie gateway on the Mac.
    Magpie,
}

impl NetChannel {
    pub const ALL: [NetChannel; 2] = [NetChannel::Proxy, NetChannel::Magpie];

    pub fn index(self) -> usize {
        match self {
            NetChannel::Proxy => 0,
            NetChannel::Magpie => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NetChannel::Proxy => "proxy",
            NetChannel::Magpie => "magpie",
        }
    }

    /// Prefix between `ssh-` and the alias in the per-host wrapper filename.
    pub fn wrapper_infix(self) -> &'static str {
        match self {
            NetChannel::Proxy => "",
            NetChannel::Magpie => "magpie-",
        }
    }

    pub fn wrapper_filename(self, alias: &str) -> String {
        format!("ssh-{}{}", self.wrapper_infix(), alias)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_have_distinct_wrapper_names() {
        assert_eq!(NetChannel::Proxy.wrapper_filename("gpu-a"), "ssh-gpu-a");
        assert_eq!(
            NetChannel::Magpie.wrapper_filename("gpu-a"),
            "ssh-magpie-gpu-a"
        );
        assert_eq!(NetChannel::ALL.len(), 2);
    }
}
