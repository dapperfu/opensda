//! Command line compatible with P&E `pegdbserver_power_console` (v6.51).
//!
//! Arguments are `-flag` or `-flag=value`, case-insensitive. Unknown flags
//! are ignored silently, as P&E does.

/// Help text as P&E prints it, except for the example line at the end
/// (P&E's reads `pegdbserver_console  -startserver -device=Freescale_KL2x_KL25Z128M4`).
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
-gdbmiport=n : Enables GDB/MI interface, using port number n
-kernel=OS : Enables kernel aware debugging for the specified OS. (Eg. freertos)
-uncensorpassword=n : Attempts to uncensor processor with password n (hexadecimal)
-outputdebugfiletimed : Generates a timed debug .out file in the P&E plugin directory
-outputdebugfile : Generates a debug .out file in the P&E plugin directory

Example of a GDB Server Launch :

opensda-server -startserver -device=MPC5744P
";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    /// The arguments exactly as given, for the `Command line arguments:` echo.
    pub raw: Vec<String>,
    pub start_server: bool,
    pub device: Option<String>,
    /// Unvalidated `-serverport=` text; P&E reports a bad value only when starting.
    pub server_port: Option<String>,
    pub server_ip: Option<String>,
    pub use_external_ip: bool,
    pub interface: Option<String>,
    pub port: Option<String>,
    pub speed_khz: u32,
    pub attach_only: bool,
    pub use_jtag: bool,
    pub reset_delay_ms: u32,
    pub show_flash_status: bool,
    pub verbose: bool,
    pub single_session: bool,
    pub config_file: Option<String>,
    /// Set when `-configfile=` could not be read; P&E prints an error and exits.
    pub config_error: bool,
    pub core_num: u32,
    pub gdbmi_port: Option<String>,
    pub kernel: Option<String>,
    pub uncensor_password: Option<String>,
    pub output_debug_file: bool,
    pub output_debug_file_timed: bool,
    pub device_list: bool,
    pub show_hardware: bool,
    pub help: bool,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            raw: Vec::new(),
            start_server: false,
            device: None,
            server_port: None,
            server_ip: None,
            use_external_ip: false,
            interface: None,
            port: None,
            speed_khz: 5000,
            attach_only: false,
            use_jtag: false,
            reset_delay_ms: 0,
            show_flash_status: false,
            verbose: false,
            single_session: false,
            config_file: None,
            config_error: false,
            core_num: 0,
            gdbmi_port: None,
            kernel: None,
            uncensor_password: None,
            output_debug_file: false,
            output_debug_file_timed: false,
            device_list: false,
            show_hardware: false,
            help: false,
        }
    }
}

impl Args {
    /// Parse arguments (excluding argv[0]). `-configfile=` lines of the form
    /// `flag=value` (or `-flag=value`) are applied first; the command line wins.
    pub fn parse<I: IntoIterator<Item = String>>(it: I) -> Args {
        let mut a = Args { raw: it.into_iter().collect(), ..Args::default() };
        let raw = a.raw.clone();
        if let Some(cf) = raw.iter().find_map(|s| {
            let (k, v) = split(s);
            (k == "configfile").then(|| v.unwrap_or("").to_string())
        }) {
            a.config_file = Some(cf.clone());
            match std::fs::read_to_string(&cf) {
                Ok(text) => {
                    for line in text.lines() {
                        let l = line.trim();
                        if l.is_empty() || l.starts_with(';') || l.starts_with('#') || l.starts_with('[') {
                            continue;
                        }
                        let l = if l.starts_with('-') { l.to_string() } else { format!("-{l}") };
                        a.apply(&l);
                    }
                }
                Err(_) => a.config_error = true,
            }
        }
        for s in &raw {
            a.apply(s);
        }
        a
    }

    fn apply(&mut self, s: &str) {
        let (k, v) = split(s);
        let v = v.map(str::to_string);
        let n = |v: &Option<String>| v.as_deref().and_then(|v| v.trim().parse::<u32>().ok());
        match k.as_str() {
            "startserver" => self.start_server = true,
            "device" => self.device = v,
            "serverport" => self.server_port = v,
            "serverip" => self.server_ip = v,
            "useexternalip" => self.use_external_ip = true,
            "interface" => self.interface = v,
            "port" => self.port = v,
            "speed" => self.speed_khz = n(&v).unwrap_or(self.speed_khz),
            "attachonly" => self.attach_only = true,
            "usejtag" => self.use_jtag = true,
            "resetdelay" => self.reset_delay_ms = n(&v).unwrap_or(0),
            "showflashstatus" => self.show_flash_status = true,
            "verbose" => self.verbose = true,
            "singlesession" => self.single_session = true,
            "configfile" => {}
            "corenum" => self.core_num = n(&v).unwrap_or(0),
            "gdbmiport" => self.gdbmi_port = v,
            "kernel" => self.kernel = v,
            "uncensorpassword" => self.uncensor_password = v,
            "outputdebugfile" => self.output_debug_file = true,
            "outputdebugfiletimed" => self.output_debug_file_timed = true,
            "devicelist" => self.device_list = true,
            "showhardware" => self.show_hardware = true,
            "help" | "?" | "h" => self.help = true,
            _ => {}
        }
    }

    /// The `Command line arguments: ` line (every argument followed by a space).
    pub fn echo(&self) -> String {
        let mut s = String::from("Command line arguments: ");
        for a in &self.raw {
            s.push_str(a);
            s.push(' ');
        }
        s
    }

    /// TCP port, or `Err(text)` for P&E's "Illegal Port Number" error.
    pub fn port_number(&self) -> Result<u16, String> {
        match &self.server_port {
            None => Ok(7224),
            Some(p) => p.trim().parse::<u16>().map_err(|_| p.clone()),
        }
    }

    /// IP address the servers listen on and report. P&E v6.51 still binds
    /// 127.0.0.1 with `-useexternalip` (seen on a host with LAN addresses).
    pub fn bind_ip(&self) -> String {
        self.server_ip.clone().unwrap_or_else(|| "127.0.0.1".into())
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
        Args::parse(v.iter().map(|s| s.to_string()))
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
        assert_eq!(a.port_number(), Ok(7224));
        assert_eq!(a.bind_ip(), "127.0.0.1");
        assert_eq!(
            a.echo(),
            "Command line arguments: -device=MPC5744P -startserver -singlesession -serverport=7224 -interface=OPENSDA -speed=5000 -port=USB1 -corenum=0 "
        );
    }

    #[test]
    fn case_and_defaults() {
        let a = p(&["-StartServer", "-SERVERPORT=1234", "-UseExternalIP", "-AttachOnly", "-bogus"]);
        assert!(a.start_server && a.attach_only);
        assert_eq!(a.port_number(), Ok(1234));
        assert_eq!(a.port, None);
        assert_eq!(a.speed_khz, 5000);
        assert_eq!(a.bind_ip(), "127.0.0.1");
        assert_eq!(p(&[]).echo(), "Command line arguments: ");
    }

    #[test]
    fn bad_port_is_reported_late() {
        assert_eq!(p(&["-serverport=abc"]).port_number(), Err("abc".into()));
    }

    #[test]
    fn missing_config_file() {
        assert!(p(&["-configfile=/nonexistent/x.ini", "-devicelist"]).config_error);
    }

    #[test]
    fn help_matches_pe() {
        assert!(HELP.starts_with("List of valid parameters\n-devicelist : "));
        assert!(HELP.ends_with("\n\nExample of a GDB Server Launch :\n\nopensda-server -startserver -device=MPC5744P\n"));
        assert_eq!(HELP.lines().filter(|l| l.starts_with('-')).count(), 23);
    }
}
