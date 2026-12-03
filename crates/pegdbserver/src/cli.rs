//! Command line compatible with P&E `pegdbserver_power_console`.
//!
//! Arguments are `-flag` or `-flag=value`, case-insensitive. Unknown flags
//! are warned about but ignored so wrapper tools passing newer options work.

pub const HELP: &str = "\
List of valid parameters
-devicelist : Displays valid device name list and terminates
-device=n : Specify the device name being debugged
-startserver : Start the server listening for a connection from GDB
-serverport=n : Server TCP/IP port number is n (by default 7224)
-useexternalip : Server TCP/IP IP address is the PCs IP address (instead of localhost)
-serverip=n : Server TCP/IP IP address is nnn.nnn.nnn.nnn
-showhardware : Shows list of autodetected P&E debug hardware/ports
-interface=n : Specify P&E hardware interface
-port=n : Choose hardware number/ip/name/serialnumber n. Default is USB1
-attachonly : Do not reset the device on connection (default OFF)
-speed=n : Shift frequency is n KHz. Default is 5000 KHz.
-usejtag : Sets the communication style to JTAG. (default OFF)
-resetdelay=n : Delay n milliseconds after reset.
-showflashstatus : Show flash programming dialog during programming
-verbose : Displays messages of the debug and communications session
-singlesession : GDB Server will automatically close after GDB client disconnects
-configfile=config.ini : Specify an ini file to read settings from.
-corenum : Sets current device core. (defaults to 0)

Example of a GDB Server Launch :

pegdbserver_power_console -startserver -device=MPC5744P
";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub start_server: bool,
    pub device: Option<String>,
    pub server_port: u16,
    pub server_ip: Option<String>,
    pub use_external_ip: bool,
    pub interface: Option<String>,
    pub port: String,
    pub speed_khz: u32,
    pub attach_only: bool,
    pub use_jtag: bool,
    pub reset_delay_ms: u32,
    pub verbose: bool,
    pub single_session: bool,
    pub config_file: Option<String>,
    pub core_num: u32,
    pub device_list: bool,
    pub show_hardware: bool,
    pub help: bool,
    pub unknown: Vec<String>,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            start_server: false,
            device: None,
            server_port: 7224,
            server_ip: None,
            use_external_ip: false,
            interface: None,
            port: "USB1".into(),
            speed_khz: 5000,
            attach_only: false,
            use_jtag: false,
            reset_delay_ms: 0,
            verbose: false,
            single_session: false,
            config_file: None,
            core_num: 0,
            device_list: false,
            show_hardware: false,
            help: false,
            unknown: Vec::new(),
        }
    }
}

fn num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.trim().parse().map_err(|_| format!("invalid value for -{flag}: {v}"))
}

impl Args {
    /// Parse arguments (excluding argv[0]). Also reads `-configfile=` lines
    /// of the form `flag=value` (or `-flag=value`); command line wins.
    pub fn parse<I: IntoIterator<Item = String>>(it: I) -> Result<Args, String> {
        let mut a = Args::default();
        let argv: Vec<String> = it.into_iter().collect();
        // Config file first so explicit args override it.
        if let Some(cf) = argv.iter().find_map(|s| {
            let (k, v) = split(s);
            (k == "configfile").then(|| v.unwrap_or("").to_string())
        }) {
            let text = std::fs::read_to_string(&cf).map_err(|e| format!("cannot read config file {cf}: {e}"))?;
            for line in text.lines() {
                let l = line.trim();
                if l.is_empty() || l.starts_with(';') || l.starts_with('#') || l.starts_with('[') {
                    continue;
                }
                let l = if l.starts_with('-') { l.to_string() } else { format!("-{l}") };
                a.apply(&l)?;
            }
        }
        for s in &argv {
            a.apply(s)?;
        }
        Ok(a)
    }

    fn apply(&mut self, s: &str) -> Result<(), String> {
        let (k, v) = split(s);
        let val = |name: &str| v.map(str::to_string).ok_or_else(|| format!("-{name} requires a value"));
        match k.as_str() {
            "startserver" => self.start_server = true,
            "device" => self.device = Some(val("device")?),
            "serverport" => self.server_port = num("serverport", &val("serverport")?)?,
            "serverip" => self.server_ip = Some(val("serverip")?),
            "useexternalip" => self.use_external_ip = true,
            "interface" => self.interface = Some(val("interface")?),
            "port" => self.port = val("port")?,
            "speed" => self.speed_khz = num("speed", &val("speed")?)?,
            "attachonly" => self.attach_only = true,
            "usejtag" => self.use_jtag = true,
            "resetdelay" => self.reset_delay_ms = num("resetdelay", &val("resetdelay")?)?,
            "verbose" => self.verbose = true,
            "singlesession" => self.single_session = true,
            "configfile" => self.config_file = Some(val("configfile")?),
            "corenum" => self.core_num = v.map(|v| num("corenum", v)).transpose()?.unwrap_or(0),
            "devicelist" => self.device_list = true,
            "showhardware" => self.show_hardware = true,
            "help" | "?" | "h" => self.help = true,
            _ => self.unknown.push(s.to_string()),
        }
        Ok(())
    }

    /// Address to bind the listening socket to.
    pub fn bind_addr(&self) -> String {
        let ip = match (&self.server_ip, self.use_external_ip) {
            (Some(ip), _) => ip.clone(),
            (None, true) => "0.0.0.0".into(),
            (None, false) => "127.0.0.1".into(),
        };
        format!("{ip}:{}", self.server_port)
    }
}

/// Split `-Key=Value` into lowercase key and optional value.
fn split(s: &str) -> (String, Option<&str>) {
    let s = s.trim_start_matches(['-', '/']);
    match s.split_once('=') {
        Some((k, v)) => (k.to_ascii_lowercase(), Some(v)),
        None => (s.to_ascii_lowercase(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Args {
        Args::parse(v.iter().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn s32ds_argv() {
        let a = p(&[
            "-device=MPC5744P", "-startserver", "-singlesession", "-serverport=7224",
            "-interface=OPENSDA", "-speed=5000", "-port=USB1", "-corenum=0",
        ]);
        assert!(a.start_server && a.single_session);
        assert_eq!(a.device.as_deref(), Some("MPC5744P"));
        assert_eq!(a.interface.as_deref(), Some("OPENSDA"));
        assert_eq!(a.bind_addr(), "127.0.0.1:7224");
        assert!(a.unknown.is_empty());
    }

    #[test]
    fn case_and_defaults() {
        let a = p(&["-StartServer", "-SERVERPORT=1234", "-UseExternalIP", "-AttachOnly", "-bogus"]);
        assert!(a.start_server && a.attach_only);
        assert_eq!(a.server_port, 1234);
        assert_eq!(a.port, "USB1");
        assert_eq!(a.speed_khz, 5000);
        assert_eq!(a.bind_addr(), "0.0.0.0:1234");
        assert_eq!(a.unknown, vec!["-bogus"]);
    }

    #[test]
    fn bad_number() {
        assert!(Args::parse(["-serverport=abc".to_string()]).is_err());
    }
}
