<#
.SYNOPSIS
Binds Windows' own WinUSB driver to the debug interface of attached P&E OpenSDA probes.

.DESCRIPTION
Equivalent to Device Manager > Update driver > Let me pick > "WinUsb Device".
The driver is the Microsoft-signed winusb.inf that ships with Windows: nothing is
downloaded and no certificate is installed. Only USB interface 2 of VID 1357,
PID 0080-008F is changed. Run once per probe; asks for administrator rights.

Undo: Device Manager > the device > Uninstall device, then replug the board.

.PARAMETER DryRun
Show what would be changed, without administrator rights and without changing anything.

.PARAMETER Force
Replace a driver that is already bound to the interface (for example P&E's own).
P&E's tools stop seeing the probe until their driver is put back.
#>
[CmdletBinding()]
param([switch]$DryRun, [switch]$Force, [string]$LogFile)

$ErrorActionPreference = 'Stop'

# Interface GUID opensda-server finds the probe by (it reads it back from the registry).
$InterfaceGuid = '{0D6C1B52-3E0B-4B0C-9C55-6F1B8F0E5DA1}'

function Write-Log([string]$Text) {
    Write-Host $Text
    if ($LogFile) { Add-Content -LiteralPath $LogFile -Value $Text -Encoding utf8 }
}

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class OpensdaDriver {
    [StructLayout(LayoutKind.Sequential)]
    struct DevInfo { public int cbSize; public Guid ClassGuid; public uint DevInst; public IntPtr Reserved; }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct InstallParams {
        public int cbSize; public uint Flags; public uint FlagsEx; public IntPtr hwndParent;
        public IntPtr InstallMsgHandler; public IntPtr InstallMsgHandlerContext; public IntPtr FileQueue;
        public IntPtr ClassInstallReserved; public uint Reserved;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string DriverPath;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct DrvInfo {
        public int cbSize; public uint DriverType; public IntPtr Reserved;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string Description;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string MfgName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string ProviderName;
        public long DriverDate; public ulong DriverVersion;
    }

    const string Dll = "setupapi.dll";
    [DllImport(Dll, SetLastError = true)] static extern IntPtr SetupDiCreateDeviceInfoList(IntPtr cls, IntPtr hwnd);
    [DllImport(Dll, SetLastError = true)] static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiOpenDeviceInfoW(IntPtr set, string id, IntPtr hwnd, uint flags, ref DevInfo d);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiGetDeviceInstallParamsW(IntPtr set, ref DevInfo d, ref InstallParams p);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiSetDeviceInstallParamsW(IntPtr set, ref DevInfo d, ref InstallParams p);
    [DllImport(Dll, SetLastError = true)]
    static extern bool SetupDiBuildDriverInfoList(IntPtr set, ref DevInfo d, uint type);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiEnumDriverInfoW(IntPtr set, ref DevInfo d, uint type, uint index, ref DrvInfo i);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiGetDriverInfoDetailW(IntPtr set, ref DevInfo d, ref DrvInfo i, IntPtr buf, int size, out int need);
    [DllImport(Dll, SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr SetupDiCreateDevRegKeyW(IntPtr set, ref DevInfo d, uint scope, uint profile, uint type, IntPtr inf, string section);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    static extern int RegSetValueExW(IntPtr key, string name, int reserved, int type, byte[] data, int size);
    [DllImport("advapi32.dll")] static extern int RegCloseKey(IntPtr key);
    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool DiInstallDevice(IntPtr hwnd, IntPtr set, ref DevInfo d, ref DrvInfo i, uint flags, out bool reboot);

    const uint SPDIT_CLASSDRIVER = 1, DI_ENUMSINGLEINF = 0x10000, DI_FLAGSEX_ALLOWEXCLUDEDDRVS = 0x800;
    const string WantedId = "USB\\MS_COMP_WINUSB";

    static void Check(bool ok, string what) {
        if (!ok) { var e = new Win32Exception(); throw new Exception(what + ": " + e.Message + " (0x" + e.NativeErrorCode.ToString("X8") + ")"); }
    }

    static string HardwareIds(IntPtr set, ref DevInfo d, ref DrvInfo i) {
        int need;
        SetupDiGetDriverInfoDetailW(set, ref d, ref i, IntPtr.Zero, 0, out need);
        if (need <= 0) Check(false, "SetupDiGetDriverInfoDetail");
        IntPtr buf = Marshal.AllocHGlobal(need);
        try {
            // SP_DRVINFO_DETAIL_DATA_W: sizeof is 1584 on x64, 1570 on x86; the ids follow the fixed fields.
            Marshal.WriteInt32(buf, IntPtr.Size == 8 ? 1584 : 1570);
            Check(SetupDiGetDriverInfoDetailW(set, ref d, ref i, buf, need, out need), "SetupDiGetDriverInfoDetail");
            var b = new byte[need];
            Marshal.Copy(buf, b, 0, need);
            return Encoding.Unicode.GetString(b, 0, need & ~1);
        } finally { Marshal.FreeHGlobal(buf); }
    }

    // Returns the driver description; installs it unless dryRun.
    public static string Bind(string instanceId, string infPath, string guid, bool dryRun, out bool reboot) {
        reboot = false;
        IntPtr set = SetupDiCreateDeviceInfoList(IntPtr.Zero, IntPtr.Zero);
        Check(set != new IntPtr(-1), "SetupDiCreateDeviceInfoList");
        try {
            var d = new DevInfo(); d.cbSize = Marshal.SizeOf(typeof(DevInfo));
            Check(SetupDiOpenDeviceInfoW(set, instanceId, IntPtr.Zero, 0, ref d), "SetupDiOpenDeviceInfo");
            var p = new InstallParams(); p.cbSize = Marshal.SizeOf(typeof(InstallParams));
            Check(SetupDiGetDeviceInstallParamsW(set, ref d, ref p), "SetupDiGetDeviceInstallParams");
            p.Flags |= DI_ENUMSINGLEINF; p.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS; p.DriverPath = infPath;
            Check(SetupDiSetDeviceInstallParamsW(set, ref d, ref p), "SetupDiSetDeviceInstallParams");
            Check(SetupDiBuildDriverInfoList(set, ref d, SPDIT_CLASSDRIVER), "SetupDiBuildDriverInfoList");
            for (uint n = 0; ; n++) {
                var i = new DrvInfo(); i.cbSize = Marshal.SizeOf(typeof(DrvInfo));
                if (!SetupDiEnumDriverInfoW(set, ref d, SPDIT_CLASSDRIVER, n, ref i)) {
                    Check(false, "WinUsb Device not found in " + infPath);
                }
                if (HardwareIds(set, ref d, ref i).IndexOf(WantedId, StringComparison.OrdinalIgnoreCase) < 0) continue;
                if (dryRun) return i.Description;
                // DICS_FLAG_GLOBAL, DIREG_DEV: the device's "Device Parameters" key.
                IntPtr key = SetupDiCreateDevRegKeyW(set, ref d, 1, 0, 1, IntPtr.Zero, null);
                Check(key != new IntPtr(-1), "SetupDiCreateDevRegKey");
                byte[] data = Encoding.Unicode.GetBytes(guid + "\0\0");
                int r = RegSetValueExW(key, "DeviceInterfaceGUIDs", 0, 7, data, data.Length);
                RegCloseKey(key);
                if (r != 0) throw new Win32Exception(r);
                Check(DiInstallDevice(IntPtr.Zero, set, ref d, ref i, 0, out reboot), "DiInstallDevice");
                return i.Description;
            }
        } finally { SetupDiDestroyDeviceInfoList(set); }
    }
}
'@

try {
    $nodes = @(Get-PnpDevice -PresentOnly | Where-Object InstanceId -match '^USB\\VID_1357&PID_008[0-9A-F]&MI_02\\')
    if (-not $nodes) { throw 'No OpenSDA probe (VID 1357, PID 008x) is attached.' }

    $todo = @()
    foreach ($n in $nodes) {
        $service = (Get-PnpDeviceProperty -InstanceId $n.InstanceId -KeyName DEVPKEY_Device_Service).Data
        if ($service -eq 'WinUSB') {
            Write-Log "$($n.InstanceId): WinUSB is already bound."
        } elseif ($service -and -not $Force) {
            Write-Log "$($n.InstanceId): bound to '$service'. Pass -Force to replace it."
        } else {
            $todo += $n
        }
    }

    $admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    if ($todo -and -not $DryRun -and -not $admin) {
        Write-Log 'Asking for administrator rights...'
        $log = [IO.Path]::GetTempFileName()
        $argList = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`" -LogFile `"$log`""
        if ($Force) { $argList += ' -Force' }
        $p = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList $argList
        Get-Content -LiteralPath $log -Encoding utf8
        Remove-Item -LiteralPath $log
        exit $p.ExitCode
    }

    foreach ($n in $todo) {
        $reboot = $false
        $name = [OpensdaDriver]::Bind($n.InstanceId, "$env:windir\INF\winusb.inf", $InterfaceGuid, [bool]$DryRun, [ref]$reboot)
        if ($DryRun) {
            Write-Log "$($n.InstanceId) ($($n.FriendlyName)): would bind '$name' from winusb.inf."
        } else {
            Write-Log "$($n.InstanceId) ($($n.FriendlyName)): bound '$name' from winusb.inf."
            if ($reboot) { Write-Log 'Windows asks for a restart to finish.' }
        }
    }
} catch {
    Write-Log "ERROR: $($_.Exception.Message)"
    exit 1
}
