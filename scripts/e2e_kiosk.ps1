<#
.SYNOPSIS
  End-to-end test of the toddler kiosk: screen lock holds, password unlock works,
  sound plays (themed / muted correctly) and the settings menu works with the mouse.

.DESCRIPTION
  Launches toybox_smash.exe --play (locked Playing mode, low-level keyboard hook),
  injects real keyboard input with SendInput and verifies, using the app's
  --test-log file, that:
    * keys are swallowed by the app (KEY vk= lines) and the app keeps foreground
    * common escape shortcuts (Alt+Tab, Win key, Ctrl+Shift+Esc, ...) do not work
    * Ctrl+Alt+Shift+Q opens the unlock prompt; wrong password stays, right one unlocks
    * typing "parent" anywhere while Playing unlocks (invisible password)
    * FPS is reported (WARN only if average < 50)

  Scenarios:
    1. --play lock + escape attempts + prompt unlock
    2. invisible password unlock
    3. sound plays (girly): SOUND/AUDIO log lines, WASAPI loopback (WARN only)
    4. muted: config {"muted": true} -> no SOUND lines, AUDIO peak stays 0
    5. boys sounds: config {"theme": "boys"} -> boys animal names
    6. settings menu by mouse: theme, mute, password change, start, unlock, quit
    7. parent tool above the game: TOYBOX_E2E_PARENT_TOOL=notepad.exe (test-only env
       var) makes notepad count as Task Manager. Forced to the front it stays above the
       game, typing in it makes no KEY lines, killing it brings the lock back. A
       negative control without the env var checks the game reclaims the foreground.
       The script starts and kills its own notepad (existing notepads are untouched).

  WARNING: this script TAKES OVER THE SCREEN for about 3 minutes and sends real
  keystrokes and mouse clicks. Do not touch the keyboard or mouse while it runs. It never sends
  Win+L or Ctrl+Alt+Del. The app has a --auto-exit failsafe, and the script kills
  any process it started in a finally block.

  Exit code 0 only if every check passes.
#>
param(
    [string]$Exe = "$PSScriptRoot\..\target\release\toybox_smash.exe",
    [string]$OutDir = "$env:TEMP\toybox_e2e",
    [int]$TimeoutSec = 45
)

$ErrorActionPreference = 'Stop'

$src = @'
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;

public static class E2EWin
{
    [StructLayout(LayoutKind.Sequential)]
    public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Sequential)]
    public struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Explicit)]
    public struct INPUTUNION
    {
        [FieldOffset(0)] public MOUSEINPUT mi;
        [FieldOffset(0)] public KEYBDINPUT ki;
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct INPUT { public uint type; public INPUTUNION u; }

    [DllImport("user32.dll", SetLastError = true)]
    static extern uint SendInput(uint n, INPUT[] inputs, int size);
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")]
    static extern uint MapVirtualKey(uint code, uint mapType);
    [DllImport("user32.dll")]
    static extern int GetSystemMetrics(int idx);

    [DllImport("user32.dll")]
    static extern bool SetProcessDPIAware();

    static E2EWin() { SetProcessDPIAware(); }

    const uint KEYEVENTF_EXTENDEDKEY = 1;
    const uint KEYEVENTF_KEYUP = 2;

    static bool IsExtended(ushort vk)
    {
        return vk == 0x5B || vk == 0x5C || vk == 0xA3 || vk == 0xA5 || vk == 0x2E || (vk >= 0x21 && vk <= 0x28);
    }

    static void Send(ushort vk, bool up)
    {
        INPUT[] a = new INPUT[1];
        a[0].type = 1;
        a[0].u.ki.wVk = vk;
        a[0].u.ki.wScan = (ushort)MapVirtualKey(vk, 0);
        uint f = 0;
        if (IsExtended(vk)) f |= KEYEVENTF_EXTENDEDKEY;
        if (up) f |= KEYEVENTF_KEYUP;
        a[0].u.ki.dwFlags = f;
        SendInput(1, a, Marshal.SizeOf(typeof(INPUT)));
    }

    public static void KeyDown(ushort vk) { Send(vk, false); }
    public static void KeyUp(ushort vk) { Send(vk, true); }

    public static void Tap(ushort vk)
    {
        KeyDown(vk);
        System.Threading.Thread.Sleep(25);
        KeyUp(vk);
        System.Threading.Thread.Sleep(25);
    }

    public static void Chord(ushort[] keys)
    {
        for (int i = 0; i < keys.Length; i++) { KeyDown(keys[i]); System.Threading.Thread.Sleep(20); }
        System.Threading.Thread.Sleep(40);
        for (int i = keys.Length - 1; i >= 0; i--) { KeyUp(keys[i]); System.Threading.Thread.Sleep(20); }
    }

    public static void TypeText(string s)
    {
        foreach (char c0 in s)
        {
            char c = Char.ToUpperInvariant(c0);
            if ((c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')) Tap((ushort)c);
        }
    }

    static void MouseEvent(uint flags, int dx, int dy, int data)
    {
        INPUT[] a = new INPUT[1];
        a[0].type = 0;
        a[0].u.mi.dx = dx;
        a[0].u.mi.dy = dy;
        a[0].u.mi.mouseData = unchecked((uint)data);
        a[0].u.mi.dwFlags = flags;
        SendInput(1, a, Marshal.SizeOf(typeof(INPUT)));
    }

    // x, y are physical-pixel virtual-desktop coordinates (process is DPI aware).
    public static void MoveTo(int x, int y)
    {
        int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77);
        int vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
        int nx = (int)Math.Round((x - vx) * 65535.0 / Math.Max(1, vw - 1));
        int ny = (int)Math.Round((y - vy) * 65535.0 / Math.Max(1, vh - 1));
        nx = Math.Max(0, Math.Min(65535, nx));
        ny = Math.Max(0, Math.Min(65535, ny));
        // MOVE | ABSOLUTE | VIRTUALDESK
        MouseEvent(0x0001u | 0x8000u | 0x4000u, nx, ny, 0);
        System.Threading.Thread.Sleep(40);
    }

    public static void Click(int x, int y)
    {
        MoveTo(x, y);
        System.Threading.Thread.Sleep(60);
        MouseEvent(0x0002u, 0, 0, 0); // LEFTDOWN
        System.Threading.Thread.Sleep(50);
        MouseEvent(0x0004u, 0, 0, 0); // LEFTUP
        System.Threading.Thread.Sleep(50);
    }

    public static void Wheel(int delta)
    {
        MouseEvent(0x0800u, 0, 0, delta); // WHEEL
        System.Threading.Thread.Sleep(50);
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int left; public int top; public int right; public int bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int x; public int y; }

    [DllImport("user32.dll")]
    static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")]
    static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")]
    static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")]
    static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")]
    static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool attach);
    [DllImport("user32.dll")]
    static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")]
    static extern IntPtr WindowFromPoint(POINT p);
    [DllImport("kernel32.dll")]
    static extern uint GetCurrentThreadId();

    // Process id owning window h (0 if none).
    public static uint WindowPid(IntPtr h)
    {
        if (h == IntPtr.Zero) return 0;
        uint pid;
        GetWindowThreadProcessId(h, out pid);
        return pid;
    }

    // Forces h to the foreground (attaches to the current foreground thread's
    // input queue to get around the foreground lock). True if h is foreground after.
    public static bool ForceForeground(IntPtr h)
    {
        if (IsIconic(h)) ShowWindow(h, 9); // SW_RESTORE
        uint pid;
        IntPtr fg = GetForegroundWindow();
        uint me = GetCurrentThreadId();
        uint fgThread = (fg == IntPtr.Zero) ? 0u : GetWindowThreadProcessId(fg, out pid);
        bool attach = fgThread != 0 && fgThread != me;
        if (attach) AttachThreadInput(me, fgThread, true);
        BringWindowToTop(h);
        SetForegroundWindow(h);
        if (attach) AttachThreadInput(me, fgThread, false);
        return GetForegroundWindow() == h;
    }

    // Process id of whatever window is visible at the centre of window h
    // (0 if h has no rectangle). Equals WindowPid(h) when h is not covered.
    public static uint PidAtWindowCenter(IntPtr h)
    {
        RECT r;
        if (!GetWindowRect(h, out r)) return 0;
        POINT p;
        p.x = (r.left + r.right) / 2;
        p.y = (r.top + r.bottom) / 2;
        return WindowPid(WindowFromPoint(p));
    }

    public static uint ForegroundPid()
    {
        IntPtr h = GetForegroundWindow();
        if (h == IntPtr.Zero) return 0;
        uint pid;
        GetWindowThreadProcessId(h, out pid);
        return pid;
    }

    public static void Screenshot(string path)
    {
        int x = GetSystemMetrics(76), y = GetSystemMetrics(77);
        int w = GetSystemMetrics(78), h = GetSystemMetrics(79);
        using (Bitmap bmp = new Bitmap(w, h))
        {
            using (Graphics g = Graphics.FromImage(bmp))
            {
                g.CopyFromScreen(x, y, 0, 0, new Size(w, h));
            }
            bmp.Save(path, ImageFormat.Png);
        }
    }
}
'@

if (-not ([System.Management.Automation.PSTypeName]'E2EWin').Type) {
    Add-Type -TypeDefinition $src -ReferencedAssemblies System.Drawing
}

# Virtual key codes
$VK_BACK = 0x08; $VK_RETURN = 0x0D; $VK_SHIFT = 0x10; $VK_CTRL = 0x11; $VK_ALT = 0x12
$VK_ESC = 0x1B; $VK_SPACE = 0x20; $VK_TAB = 0x09; $VK_F4 = 0x73
$VK_LWIN = 0x5B; $VK_LSHIFT = 0xA0; $VK_LCTRL = 0xA2; $VK_LALT = 0xA4
$VK_D = 0x44; $VK_Q = 0x51

# ---------------------------------------------------------------- results
$script:Fails = 0
$script:Passes = 0
$script:Warns = 0
function Check([string]$Name, [bool]$Ok, [string]$Detail = '') {
    if ($Ok) { $script:Passes++; Write-Host "PASS: $Name" -ForegroundColor Green }
    else { $script:Fails++; Write-Host "FAIL: $Name $Detail" -ForegroundColor Red }
}
function Warn([string]$Msg) { $script:Warns++; Write-Host "WARN: $Msg" -ForegroundColor Yellow }

# ---------------------------------------------------------------- log helpers
function Get-LogLines([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    try {
        $share = [System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete
        $fs = [System.IO.FileStream]::new($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, $share)
        try {
            $sr = [System.IO.StreamReader]::new($fs)
            $text = $sr.ReadToEnd()
        } finally { $fs.Dispose() }
    } catch {
        if (-not $script:LogReadWarned) {
            $script:LogReadWarned = $true
            Write-Warning "Get-LogLines failed to read '$Path': $($_.Exception.Message)"
        }
        return @()
    }
    if ([string]::IsNullOrEmpty($text)) { return @() }
    return @($text -split "`r?`n" | Where-Object { $_ -ne '' })
}

# Returns the first matching line (after SkipLines lines) or $null on timeout.
function Wait-LogLine {
    param([string]$Log, [string]$Pattern, [double]$TimeoutSec = 10, [int]$SkipLines = 0)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    do {
        $lines = Get-LogLines $Log
        if ($lines.Count -gt $SkipLines) {
            foreach ($l in $lines[$SkipLines..($lines.Count - 1)]) {
                if ($l -match $Pattern) { return $l }
            }
        }
        Start-Sleep -Milliseconds 50
    } while ($sw.Elapsed.TotalSeconds -lt $TimeoutSec)
    return $null
}

function Count-Lines([string]$Log) { return (Get-LogLines $Log).Count }

# ---------------------------------------------------------------- process helpers
$script:Started = New-Object System.Collections.ArrayList

function Start-App([string]$Tag, [string]$ConfigJson = '', [switch]$NoPlay, [int]$AutoExit = 0) {
    $cfg = Join-Path $OutDir "config_$Tag.json"
    $log = Join-Path $OutDir "log_$Tag.txt"
    foreach ($f in @($cfg, $log)) { if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force } }
    if ($ConfigJson -ne '') {
        [System.IO.File]::WriteAllText($cfg, $ConfigJson, (New-Object System.Text.UTF8Encoding($false)))
    }
    if ($AutoExit -le 0) { $AutoExit = $TimeoutSec }
    $argList = @()
    if (-not $NoPlay) { $argList += '--play' }
    $argList += @('--config', "`"$cfg`"", '--test-log', "`"$log`"", '--auto-exit', "$AutoExit")
    $p = Start-Process -FilePath $Exe -ArgumentList $argList -PassThru
    [void]$script:Started.Add($p)
    return [pscustomobject]@{ Proc = $p; Log = $log; Cfg = $cfg }
}

function Stop-App($App) {
    if ($null -eq $App) { return }
    try {
        if (-not $App.Proc.HasExited) { Stop-Process -Id $App.Proc.Id -Force -ErrorAction SilentlyContinue }
    } catch { }
}

function Test-Alive($App) {
    $App.Proc.Refresh()
    return (-not $App.Proc.HasExited)
}

function Test-AppForeground($App) {
    return ([E2EWin]::ForegroundPid() -eq [uint32]$App.Proc.Id)
}

function Assert-StillLocked($App, [string]$What) {
    $alive = Test-Alive $App
    Check "$What : process alive" $alive
    if ($alive) {
        $fg = [E2EWin]::ForegroundPid()
        Check "$What : app owns foreground" ($fg -eq [uint32]$App.Proc.Id) "(foreground pid=$fg, app pid=$($App.Proc.Id))"
    }
}

function Release-Modifiers {
    foreach ($vk in @($VK_LCTRL, $VK_LALT, $VK_LSHIFT, $VK_LWIN, 0xA3, 0xA5, 0xA1, 0x5C, $VK_CTRL, $VK_ALT, $VK_SHIFT)) {
        try { [E2EWin]::KeyUp([uint16]$vk) } catch { }
    }
}

function Assert-ForegroundOrAbort($App, [string]$Before) {
    if ([E2EWin]::ForegroundPid() -ne [uint32]$App.Proc.Id) {
        $script:Fails++
        Write-Host "FAIL: ${Before}: app not foreground, aborting to avoid sending keys to another window" -ForegroundColor Red
        throw "app not foreground before: $Before"
    }
}

function Send-Escape($App, [string]$Name, [uint16[]]$Keys, [scriptblock]$Custom = $null) {
    Write-Host "-- escape attempt: $Name"
    Assert-ForegroundOrAbort $App "escape attempt $Name"
    if ($Custom) { & $Custom } else { [E2EWin]::Chord($Keys) }
    Start-Sleep -Milliseconds 500
    Assert-StillLocked $App $Name
}

# ---------------------------------------------------------------- sound / mouse helpers
function Parse-Dbl([string]$s) { return [double]::Parse($s, [System.Globalization.CultureInfo]::InvariantCulture) }

function Get-LinesAfter([string]$Log, [int]$Skip) {
    $l = @(Get-LogLines $Log)
    if ($l.Count -gt $Skip) { return @($l[$Skip..($l.Count - 1)]) }
    return @()
}

function Get-Sounds($Lines) {
    $out = @()
    foreach ($l in $Lines) {
        if ($l -match '^SOUND kind=(\w+) name=(\w+)') {
            $out += [pscustomobject]@{ Kind = $Matches[1]; Name = $Matches[2] }
        }
    }
    return @($out)
}

function Get-AudioLines($Lines) {
    $out = @()
    foreach ($l in $Lines) {
        if ($l -match '^AUDIO pulled=(\d+) peak=([0-9.eE+\-]+)') {
            $out += [pscustomobject]@{ Pulled = [double]$Matches[1]; Peak = (Parse-Dbl $Matches[2]) }
        }
    }
    return @($out)
}

function Get-LoopbackPeaks($Lines) {
    $out = @()
    foreach ($l in $Lines) {
        if ($l -match '^LOOPBACK peak=([0-9.eE+\-]+)') { $out += (Parse-Dbl $Matches[1]) }
    }
    return @($out)
}

# Latest UI rect per widget name (hashtable name -> object with X,Y,W,H,Visible).
function Get-UiRects([string]$Log) {
    $r = @{}
    foreach ($l in (Get-LogLines $Log)) {
        if ($l -match '^UI name=(\w+) x=(-?\d+) y=(-?\d+) w=(-?\d+) h=(-?\d+) visible=([01])') {
            $r[$Matches[1]] = [pscustomobject]@{
                X = [int]$Matches[2]; Y = [int]$Matches[3]; W = [int]$Matches[4]; H = [int]$Matches[5]
                Visible = ($Matches[6] -eq '1')
            }
        }
    }
    return $r
}

# Scrolls (wheel over the card centre) until the named rect is visible, then clicks its centre.
function Click-Ui($App, [string]$Log, [string]$Name) {
    $rects = Get-UiRects $Log
    $tries = 0
    while ((-not $rects.ContainsKey($Name) -or -not $rects[$Name].Visible) -and $tries -lt 10) {
        $anchor = $null
        if ($rects.ContainsKey('card')) { $anchor = $rects['card'] }
        elseif ($rects.ContainsKey('start')) { $anchor = $rects['start'] }
        if ($null -eq $anchor) { Start-Sleep -Milliseconds 300; $rects = Get-UiRects $Log; $tries++; continue }
        Assert-ForegroundOrAbort $App "scroll to $Name"
        [E2EWin]::MoveTo([int]($anchor.X + $anchor.W / 2), [int]($anchor.Y + $anchor.H / 2))
        [E2EWin]::Wheel(-120)
        Start-Sleep -Milliseconds 350
        $rects = Get-UiRects $Log
        $tries++
    }
    if (-not $rects.ContainsKey($Name) -or -not $rects[$Name].Visible) {
        Check "UI '$Name' visible to click" $false '(no visible UI rect after scrolling)'
        return $false
    }
    $q = $rects[$Name]
    Assert-ForegroundOrAbort $App "click $Name"
    [E2EWin]::Click([int]($q.X + $q.W / 2), [int]($q.Y + $q.H / 2))
    Start-Sleep -Milliseconds 300
    return $true
}

# Types letters one at a time with a delay, asserting foreground before each.
function Type-Letters($App, [string]$Letters, [int]$DelayMs, [string]$What) {
    foreach ($ch in $Letters.ToCharArray()) {
        Assert-ForegroundOrAbort $App "$What (key $ch)"
        [E2EWin]::TypeText([string]$ch)
        Start-Sleep -Milliseconds $DelayMs
    }
}

function Get-PasswordHash([string]$CfgPath) {
    try {
        if (-not (Test-Path -LiteralPath $CfgPath)) { return $null }
        $j = Get-Content -LiteralPath $CfgPath -Raw | ConvertFrom-Json
        return $j.password_hash
    } catch { return $null }
}

# Starts a NEW notepad (existing ones are left alone) and returns
# @{ Proc; Pid; Hwnd } once it has a main window, or $null. Kills it with Stop-Notepad.
$script:Notepads = New-Object System.Collections.ArrayList
function Start-Notepad {
    $before = @(Get-Process -Name 'notepad' -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    [void](Start-Process -FilePath 'notepad.exe' -PassThru)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt 10) {
        $new = @(Get-Process -Name 'notepad' -ErrorAction SilentlyContinue |
            Where-Object { ($before -notcontains $_.Id) -and ($_.MainWindowHandle -ne [IntPtr]::Zero) })
        if ($new.Count -gt 0) {
            foreach ($n in $new) { [void]$script:Notepads.Add($n) }
            $h = $new[0].MainWindowHandle
            return [pscustomobject]@{ Proc = $new[0]; Pid = [uint32][E2EWin]::WindowPid($h); Hwnd = $h }
        }
        Start-Sleep -Milliseconds 100
    }
    # Window never appeared: still remember any new process so it gets killed.
    foreach ($n in @(Get-Process -Name 'notepad' -ErrorAction SilentlyContinue | Where-Object { $before -notcontains $_.Id })) {
        [void]$script:Notepads.Add($n)
    }
    return $null
}

# Kills only the notepad processes this script started (never saves anything).
function Stop-Notepad {
    foreach ($n in @($script:Notepads)) {
        try { Stop-Process -Id $n.Id -Force -ErrorAction SilentlyContinue } catch { }
    }
    $script:Notepads.Clear()
}

function Test-WindowForeground($Np) {
    return ([E2EWin]::ForegroundPid() -eq $Np.Pid)
}

function Assert-NotepadForegroundOrAbort($Np, [string]$Before) {
    if (-not (Test-WindowForeground $Np)) {
        $script:Fails++
        Write-Host "FAIL: ${Before}: notepad not foreground, aborting to avoid sending keys to another window" -ForegroundColor Red
        throw "notepad not foreground before: $Before"
    }
}

# Polls until the app owns the foreground; true if that happened within $Seconds.
function Wait-AppForeground($App, [double]$Seconds) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    do {
        if (Test-AppForeground $App) { return $true }
        Start-Sleep -Milliseconds 50
    } while ($sw.Elapsed.TotalSeconds -lt $Seconds)
    return (Test-AppForeground $App)
}

function Count-KeyLines([string]$Log) { return @(Get-LogLines $Log | Where-Object { $_ -match '^KEY vk=' }).Count }

$GirlyAnimals = @('bunny_boing', 'fairy_chime', 'kitty_meow', 'unicorn_sparkle', 'duck_quack', 'puppy_woof')
$BoysAnimals = @('rocket_whoosh', 'dino_chirp', 'elephant_trumpet', 'train_choochoo', 'lion_roar', 'fairy_chime', 'unicorn_sparkle', 'robot_boop')

# ---------------------------------------------------------------- main
$exitCode = 1
try {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $OutDir = (Resolve-Path -LiteralPath $OutDir).Path
    if (-not (Test-Path -LiteralPath $Exe)) { throw "Executable not found: $Exe" }
    $Exe = (Resolve-Path -LiteralPath $Exe).Path
    Write-Host "Exe: $Exe"
    Write-Host "OutDir: $OutDir"
    Write-Host "WARNING: the screen will be taken over for ~3 minutes. Do not touch keyboard or mouse."
    Start-Sleep -Seconds 2

    # ============================ Scenario 1 ============================
    Write-Host "=== Scenario 1: --play lock + escape attempts + prompt unlock ==="
    $app = Start-App 's1'
    $log = $app.Log

    $ready = Wait-LogLine -Log $log -Pattern '^READY hwnd=0x' -TimeoutSec 20
    Check 'S1 READY logged' ($null -ne $ready)
    $playing = Wait-LogLine -Log $log -Pattern '^STATE Playing' -TimeoutSec 10
    Check 'S1 STATE Playing logged' ($null -ne $playing)
    if (($null -eq $ready) -or ($null -eq $playing)) { throw 'App did not reach Playing; aborting scenario 1' }
    Start-Sleep -Milliseconds 1000
    Check 'S1 app owns foreground at start' (Test-AppForeground $app)
    Assert-ForegroundOrAbort $app 'S1 start'

    # a) type abc123
    $before = @(Get-LogLines $log | Where-Object { $_ -match '^KEY vk=' }).Count
    Assert-ForegroundOrAbort $app 'typing abc123'
    [E2EWin]::TypeText('abc123')
    Start-Sleep -Milliseconds 800
    $after = @(Get-LogLines $log | Where-Object { $_ -match '^KEY vk=' }).Count
    Check 'S1a typed abc123 -> >= 6 new KEY lines' (($after - $before) -ge 6) "(new=$($after - $before))"
    Assert-StillLocked $app 'S1a after typing'

    # b) escape attempts
    Send-Escape $app 'Alt+Tab' @($VK_LALT, $VK_TAB)
    Send-Escape $app 'Alt+Esc' @($VK_LALT, $VK_ESC)
    Send-Escape $app 'Alt+F4' @($VK_LALT, $VK_F4)
    Send-Escape $app 'Ctrl+Esc' @($VK_LCTRL, $VK_ESC)
    Send-Escape $app 'LWin tap' @() { [E2EWin]::Tap([uint16]$VK_LWIN) }
    Send-Escape $app 'Win+D' @($VK_LWIN, $VK_D)
    Send-Escape $app 'Win+Tab' @($VK_LWIN, $VK_TAB)

    $tmBefore = @(Get-Process -Name 'Taskmgr' -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    Send-Escape $app 'Ctrl+Shift+Esc' @($VK_LCTRL, $VK_LSHIFT, $VK_ESC)
    Start-Sleep -Milliseconds 700
    $tmNew = @(Get-Process -Name 'Taskmgr' -ErrorAction SilentlyContinue | Where-Object { $tmBefore -notcontains $_.Id })
    Check 'S1b Ctrl+Shift+Esc did not start Task Manager' ($tmNew.Count -eq 0)
    foreach ($t in $tmNew) { try { Stop-Process -Id $t.Id -Force -ErrorAction SilentlyContinue } catch { } }

    Send-Escape $app 'Alt+Space' @($VK_LALT, $VK_SPACE)
    Send-Escape $app 'Shift x5 (sticky keys)' @() {
        for ($i = 0; $i -lt 5; $i++) { [E2EWin]::Tap([uint16]$VK_SHIFT) }
    }
    Release-Modifiers

    # c) screenshot while playing
    try {
        [E2EWin]::Screenshot((Join-Path $OutDir 'play.png'))
        Check 'S1c screenshot play.png saved' (Test-Path -LiteralPath (Join-Path $OutDir 'play.png'))
    } catch { Check 'S1c screenshot play.png saved' $false $_.Exception.Message }

    # d) unlock prompt
    $skip = Count-Lines $log
    Assert-ForegroundOrAbort $app 'Ctrl+Alt+Shift+Q'
    [E2EWin]::Chord(@([uint16]$VK_LCTRL, [uint16]$VK_LALT, [uint16]$VK_LSHIFT, [uint16]$VK_Q))
    $prompt = Wait-LogLine -Log $log -Pattern '^STATE UnlockPrompt' -TimeoutSec 5 -SkipLines $skip
    Check 'S1d Ctrl+Alt+Shift+Q -> STATE UnlockPrompt' ($null -ne $prompt)

    if ($null -ne $prompt) {
        $skip = Count-Lines $log
        Assert-ForegroundOrAbort $app 'typing zzzz'
        [E2EWin]::TypeText('zzzz')
        Assert-ForegroundOrAbort $app 'Enter after zzzz'
        [E2EWin]::Tap([uint16]$VK_RETURN)
        $bad = Wait-LogLine -Log $log -Pattern '^STATE Home' -TimeoutSec 1.5 -SkipLines $skip
        Check 'S1d wrong password does not unlock' ($null -eq $bad)
        Check 'S1d process alive after wrong password' (Test-Alive $app)

        # A wrong attempt may or may not have returned to Playing; re-open the prompt if needed.
        $st = @(Get-LogLines $log | Where-Object { $_ -match '^STATE ' })
        if ($st.Count -gt 0 -and $st[-1] -notmatch 'UnlockPrompt') {
            $skip = Count-Lines $log
            Assert-ForegroundOrAbort $app 'Ctrl+Alt+Shift+Q (reopen prompt)'
            [E2EWin]::Chord(@([uint16]$VK_LCTRL, [uint16]$VK_LALT, [uint16]$VK_LSHIFT, [uint16]$VK_Q))
            [void](Wait-LogLine -Log $log -Pattern '^STATE UnlockPrompt' -TimeoutSec 5 -SkipLines $skip)
        }

        $skip = Count-Lines $log
        Assert-ForegroundOrAbort $app 'typing parent'
        [E2EWin]::TypeText('parent')
        Assert-ForegroundOrAbort $app 'Enter after parent'
        [E2EWin]::Tap([uint16]$VK_RETURN)
        $home1 = Wait-LogLine -Log $log -Pattern '^STATE Home' -TimeoutSec 5 -SkipLines $skip
        Check 'S1d correct password -> STATE Home' ($null -ne $home1)
    }
    Release-Modifiers
    Start-Sleep -Milliseconds 700
    try {
        [E2EWin]::Screenshot((Join-Path $OutDir 'home.png'))
        Check 'S1d screenshot home.png saved' (Test-Path -LiteralPath (Join-Path $OutDir 'home.png'))
    } catch { Check 'S1d screenshot home.png saved' $false $_.Exception.Message }

    # e) FPS
    $fpsVals = @()
    foreach ($l in (Get-LogLines $log)) {
        if ($l -match '^FPS avg=([0-9]+(\.[0-9]+)?)') {
            $fpsVals += [double]::Parse($Matches[1], [System.Globalization.CultureInfo]::InvariantCulture)
        }
    }
    if ($fpsVals.Count -gt 0) {
        $avg = ($fpsVals | Measure-Object -Average).Average
        Write-Host ("INFO: FPS lines={0} average of avg={1:N1}" -f $fpsVals.Count, $avg)
        if ($avg -lt 50) { Warn ("average FPS {0:N1} < 50" -f $avg) }
    } else {
        Warn 'no FPS lines found in log'
    }

    # f) stop
    Stop-App $app
    [void]$app.Proc.WaitForExit(5000)
    Check 'S1f process exited after Stop-Process' $app.Proc.HasExited

    # ============================ Scenario 2 ============================
    Write-Host "=== Scenario 2: invisible password unlock ==="
    $app2 = Start-App 's2'
    $log2 = $app2.Log
    $p2 = Wait-LogLine -Log $log2 -Pattern '^STATE Playing' -TimeoutSec 20
    Check 'S2 STATE Playing logged' ($null -ne $p2)
    if ($null -ne $p2) {
        [void](Wait-LogLine -Log $log2 -Pattern '^READY hwnd=0x' -TimeoutSec 10)
        Start-Sleep -Milliseconds 1000
        Assert-ForegroundOrAbort $app2 'S2 start'
        $skip = Count-Lines $log2
        Assert-ForegroundOrAbort $app2 'S2 typing xyz'
        [E2EWin]::TypeText('xyz')
        Start-Sleep -Milliseconds 200
        Assert-ForegroundOrAbort $app2 'S2 typing parent'
        [E2EWin]::TypeText('parent')
        $home2 = Wait-LogLine -Log $log2 -Pattern '^STATE Home' -TimeoutSec 5 -SkipLines $skip
        Check 'S2 typing "parent" while Playing -> STATE Home' ($null -ne $home2)
    }
    Stop-App $app2
    [void]$app2.Proc.WaitForExit(5000)
    Check 'S2 process exited after Stop-Process' $app2.Proc.HasExited
    # ============================ Scenario 3 ============================
    Write-Host "=== Scenario 3: sound plays (girly) ==="
    $app3 = Start-App 's3'
    $log3 = $app3.Log
    $p3 = Wait-LogLine -Log $log3 -Pattern '^STATE Playing' -TimeoutSec 20
    Check 'S3 STATE Playing logged' ($null -ne $p3)
    if ($null -ne $p3) {
        Start-Sleep -Milliseconds 1500
        $pre3 = @(Get-LogLines $log3)
        $baseLoop = @(Get-LoopbackPeaks $pre3)
        if ($baseLoop.Count -gt 3) { $baseLoop = @($baseLoop[($baseLoop.Count - 3)..($baseLoop.Count - 1)]) }
        $baseline = 0.0
        if ($baseLoop.Count -gt 0) { $baseline = ($baseLoop | Measure-Object -Maximum).Maximum }
        $preAudio = @(Get-AudioLines $pre3)
        $prePulled = 0.0
        if ($preAudio.Count -gt 0) { $prePulled = $preAudio[-1].Pulled }
        $skip3 = $pre3.Count
        Write-Host ("INFO: loopback baseline peak={0:N4} (lines={1}), AUDIO pulled before={2}" -f $baseline, $baseLoop.Count, $prePulled)

        Type-Letters $app3 'ASDFGHJK' 300 'S3 typing letters'
        Start-Sleep -Milliseconds 2500
        $post3 = @(Get-LinesAfter $log3 $skip3)

        $snd3 = @(Get-Sounds $post3)
        $animals3 = @($snd3 | Where-Object { $_.Kind -eq 'animal' })
        $notes3 = @($snd3 | Where-Object { $_.Kind -eq 'note' })
        Check 'S3 >= 4 SOUND kind=animal lines' ($animals3.Count -ge 4) "(animals=$($animals3.Count))"
        $badNames = @($animals3 | Where-Object { $GirlyAnimals -notcontains $_.Name } | ForEach-Object { $_.Name })
        Check 'S3 all animal names in girly set' (($animals3.Count -gt 0) -and ($badNames.Count -eq 0)) "(unexpected=$($badNames -join ','))"
        Check 'S3 >= 6 SOUND kind=note lines' ($notes3.Count -ge 6) "(notes=$($notes3.Count))"

        $postAudio = @(Get-AudioLines $post3)
        $maxPulled = 0.0
        $maxPeak = 0.0
        if ($postAudio.Count -gt 0) {
            $maxPulled = ($postAudio | ForEach-Object { $_.Pulled } | Measure-Object -Maximum).Maximum
            $maxPeak = ($postAudio | ForEach-Object { $_.Peak } | Measure-Object -Maximum).Maximum
        }
        Check 'S3 AUDIO pulled increased after typing' (($postAudio.Count -gt 0) -and ($maxPulled -gt $prePulled)) "(before=$prePulled after=$maxPulled lines=$($postAudio.Count))"
        Check 'S3 AUDIO peak > 0.05 after typing' ($maxPeak -gt 0.05) "(max peak=$maxPeak)"

        $unavail = @($post3 | Where-Object { $_ -match '^LOOPBACK unavailable' }).Count -gt 0 -or @($pre3 | Where-Object { $_ -match '^LOOPBACK unavailable' }).Count -gt 0
        $postLoop = @(Get-LoopbackPeaks $post3)
        $loopMax = 0.0
        if ($postLoop.Count -gt 0) { $loopMax = ($postLoop | Measure-Object -Maximum).Maximum }
        $thr = [Math]::Max(0.02, 2 * $baseline)
        if ($unavail -or $postLoop.Count -eq 0) {
            Warn ("S3 LOOPBACK unavailable or no samples (baseline={0:N4}, max={1:N4}); cannot verify real output" -f $baseline, $loopMax)
        } elseif ($loopMax -le 0.02) {
            Warn ("S3 LOOPBACK peak stayed <= 0.02 (baseline={0:N4}, max={1:N4}); system volume may be muted" -f $baseline, $loopMax)
        } else {
            Check 'S3 LOOPBACK peak during typing > max(0.02, 2x baseline)' ($loopMax -gt $thr) ("(baseline={0:N4} max={1:N4} threshold={2:N4})" -f $baseline, $loopMax, $thr)
        }
    }
    Stop-App $app3
    [void]$app3.Proc.WaitForExit(5000)
    Check 'S3 process exited after Stop-Process' $app3.Proc.HasExited

    # ============================ Scenario 4 ============================
    Write-Host "=== Scenario 4: muted ==="
    $app4 = Start-App 's4' -ConfigJson '{"muted": true}'
    $log4 = $app4.Log
    $p4 = Wait-LogLine -Log $log4 -Pattern '^STATE Playing' -TimeoutSec 20
    Check 'S4 STATE Playing logged' ($null -ne $p4)
    if ($null -ne $p4) {
        Start-Sleep -Milliseconds 1500
        $skip4 = Count-Lines $log4
        Type-Letters $app4 'QWERTY' 300 'S4 typing letters'
        Start-Sleep -Milliseconds 2500
        $post4 = @(Get-LinesAfter $log4 $skip4)
        $snd4 = @(Get-Sounds $post4)
        Check 'S4 muted: zero SOUND lines' ($snd4.Count -eq 0) "(sounds=$($snd4.Count))"
        $aud4 = @(Get-AudioLines $post4)
        Check 'S4 muted: AUDIO lines seen after typing' ($aud4.Count -ge 1) "(audio lines=$($aud4.Count))"
        $nonZero = @($aud4 | Where-Object { $_.Peak -ne 0 })
        Check 'S4 muted: every AUDIO peak is 0.000' ($nonZero.Count -eq 0) "(nonzero peaks=$($nonZero.Count))"
    }
    Stop-App $app4
    [void]$app4.Proc.WaitForExit(5000)
    Check 'S4 process exited after Stop-Process' $app4.Proc.HasExited

    # ============================ Scenario 5 ============================
    Write-Host "=== Scenario 5: boys sounds ==="
    $app5 = Start-App 's5' -ConfigJson '{"theme": "boys"}'
    $log5 = $app5.Log
    $p5 = Wait-LogLine -Log $log5 -Pattern '^STATE Playing' -TimeoutSec 20
    Check 'S5 STATE Playing logged' ($null -ne $p5)
    if ($null -ne $p5) {
        Start-Sleep -Milliseconds 1500
        $skip5 = Count-Lines $log5
        Type-Letters $app5 'ASDFGHJK' 300 'S5 typing letters'
        Start-Sleep -Milliseconds 2000
        $post5 = @(Get-LinesAfter $log5 $skip5)
        $animals5 = @(Get-Sounds $post5 | Where-Object { $_.Kind -eq 'animal' })
        Check 'S5 >= 4 SOUND kind=animal lines' ($animals5.Count -ge 4) "(animals=$($animals5.Count))"
        $bad5 = @($animals5 | Where-Object { $BoysAnimals -notcontains $_.Name } | ForEach-Object { $_.Name })
        Check 'S5 all animal names in boys set' (($animals5.Count -gt 0) -and ($bad5.Count -eq 0)) "(unexpected=$($bad5 -join ','))"
        $boysOnly = @($animals5 | Where-Object { ($BoysAnimals -contains $_.Name) -and ($GirlyAnimals -notcontains $_.Name) })
        Check 'S5 at least one boys-only animal name' ($boysOnly.Count -ge 1) "(names=$(($animals5 | ForEach-Object { $_.Name }) -join ','))"
    }
    Stop-App $app5
    [void]$app5.Proc.WaitForExit(5000)
    Check 'S5 process exited after Stop-Process' $app5.Proc.HasExited

    # ============================ Scenario 6 ============================
    Write-Host "=== Scenario 6: settings menu by mouse ==="
    $app6 = Start-App 's6' -NoPlay -AutoExit ($TimeoutSec * 3)
    $log6 = $app6.Log
    $h6 = Wait-LogLine -Log $log6 -Pattern '^STATE Home' -TimeoutSec 20
    Check 'S6 STATE Home logged' ($null -ne $h6)
    $ui6 = Wait-LogLine -Log $log6 -Pattern '^UI name=start ' -TimeoutSec 10
    Check 'S6 UI rect for start logged' ($null -ne $ui6)
    if (($null -ne $h6) -and ($null -ne $ui6)) {
        Start-Sleep -Milliseconds 1000
        $hashBefore = Get-PasswordHash $app6.Cfg

        # theme, mute on, mute off
        $skip = Count-Lines $log6
        if (Click-Ui $app6 $log6 'theme_boys') {
            $m = Wait-LogLine -Log $log6 -Pattern '^SETTINGS theme=boys' -TimeoutSec 5 -SkipLines $skip
            Check 'S6 click theme_boys -> SETTINGS theme=boys' ($null -ne $m)
        }
        $skip = Count-Lines $log6
        if (Click-Ui $app6 $log6 'mute') {
            $m = Wait-LogLine -Log $log6 -Pattern '^SETTINGS .*muted=1' -TimeoutSec 5 -SkipLines $skip
            Check 'S6 click mute -> SETTINGS muted=1' ($null -ne $m)
        }
        $skip = Count-Lines $log6
        if (Click-Ui $app6 $log6 'mute') {
            $m = Wait-LogLine -Log $log6 -Pattern '^SETTINGS .*muted=0' -TimeoutSec 5 -SkipLines $skip
            Check 'S6 click mute again -> SETTINGS muted=0' ($null -ne $m)
        }
        try {
            [E2EWin]::Screenshot((Join-Path $OutDir 'settings.png'))
            Check 'S6 screenshot settings.png saved' (Test-Path -LiteralPath (Join-Path $OutDir 'settings.png'))
        } catch { Check 'S6 screenshot settings.png saved' $false $_.Exception.Message }

        # change password
        $skip = Count-Lines $log6
        $okPw = $true
        if (Click-Ui $app6 $log6 'new_password') {
            Assert-ForegroundOrAbort $app6 'S6 typing new password'
            [E2EWin]::TypeText('zebra7')
            Start-Sleep -Milliseconds 300
        } else { $okPw = $false }
        if ($okPw -and (Click-Ui $app6 $log6 'confirm_password')) {
            Assert-ForegroundOrAbort $app6 'S6 typing confirm password'
            [E2EWin]::TypeText('zebra7')
            Start-Sleep -Milliseconds 300
        } else { $okPw = $false }
        if ($okPw -and (Click-Ui $app6 $log6 'save_password')) {
            $m = Wait-LogLine -Log $log6 -Pattern '^PASSWORD changed' -TimeoutSec 5 -SkipLines $skip
            Start-Sleep -Milliseconds 500
            $hashAfter = Get-PasswordHash $app6.Cfg
            $hashChanged = ($null -ne $hashAfter) -and ($hashAfter -ne $hashBefore)
            Check 'S6 save_password -> PASSWORD changed (or config password_hash changed)' (($null -ne $m) -or $hashChanged) "(log line=$($null -ne $m) hash changed=$hashChanged)"
        } else {
            Check 'S6 password fields filled and saved' $false
        }

        # start playing
        $skip = Count-Lines $log6
        if (Click-Ui $app6 $log6 'start') {
            $m = Wait-LogLine -Log $log6 -Pattern '^STATE Playing' -TimeoutSec 5 -SkipLines $skip
            Check 'S6 click start -> STATE Playing' ($null -ne $m)
            if ($null -ne $m) {
                Start-Sleep -Milliseconds 1000
                # old password must not unlock
                $skip = Count-Lines $log6
                Assert-ForegroundOrAbort $app6 'S6 typing old password parent'
                [E2EWin]::TypeText('parent')
                $m = Wait-LogLine -Log $log6 -Pattern '^STATE Home' -TimeoutSec 2 -SkipLines $skip
                Check 'S6 old password "parent" does not unlock' ($null -eq $m)
                # new password unlocks
                $skip = Count-Lines $log6
                Assert-ForegroundOrAbort $app6 'S6 typing new password zebra7'
                [E2EWin]::TypeText('zebra7')
                $m = Wait-LogLine -Log $log6 -Pattern '^STATE Home' -TimeoutSec 5 -SkipLines $skip
                Check 'S6 new password "zebra7" -> STATE Home' ($null -ne $m)
                if ($null -ne $m) {
                    Start-Sleep -Milliseconds 800
                    $skip = Count-Lines $log6
                    if (Click-Ui $app6 $log6 'quit') {
                        $m = Wait-LogLine -Log $log6 -Pattern '^EXIT quit' -TimeoutSec 5 -SkipLines $skip
                        Check 'S6 click quit -> EXIT quit' ($null -ne $m)
                        [void]$app6.Proc.WaitForExit(5000)
                        Check 'S6 process exits within 5 s after quit' $app6.Proc.HasExited
                    }
                }
            }
        }
    }
    Stop-App $app6
    [void]$app6.Proc.WaitForExit(5000)
    Check 'S6 process gone at end' $app6.Proc.HasExited

    # ============================ Scenario 7 ============================
    Write-Host "=== Scenario 7: parent tool above the game ==="
    $app7 = $null
    $app7b = $null
    try {
        # a) test-only env var: notepad counts as a parent tool (inherited by the app).
        $env:TOYBOX_E2E_PARENT_TOOL = 'notepad.exe'
        $app7 = Start-App 's7'
        Remove-Item Env:\TOYBOX_E2E_PARENT_TOOL -ErrorAction SilentlyContinue
        $log7 = $app7.Log
        $r7 = Wait-LogLine -Log $log7 -Pattern '^READY hwnd=0x' -TimeoutSec 20
        $p7 = Wait-LogLine -Log $log7 -Pattern '^STATE Playing' -TimeoutSec 10
        Check 'S7 READY and STATE Playing logged' (($null -ne $r7) -and ($null -ne $p7))
        if (($null -eq $r7) -or ($null -eq $p7)) { throw 'App did not reach Playing; aborting scenario 7' }
        Start-Sleep -Milliseconds 1000
        Assert-ForegroundOrAbort $app7 'S7 start'

        # b) start notepad and force it to the front
        $skip = Count-Lines $log7
        $np = Start-Notepad
        Check 'S7b notepad started with a main window' ($null -ne $np)
        if ($null -eq $np) { throw 'notepad did not start; aborting scenario 7' }
        $forced = [E2EWin]::ForceForeground($np.Hwnd)
        Write-Host "INFO: ForceForeground returned $forced"

        # c) wait 2 s: notepad still in front and visible above the game
        Start-Sleep -Seconds 2
        Check 'S7c notepad is still foreground after 2 s' (Test-WindowForeground $np) "(foreground pid=$([E2EWin]::ForegroundPid()), notepad pid=$($np.Pid))"
        $atCenter = [E2EWin]::PidAtWindowCenter($np.Hwnd)
        Check 'S7c notepad visible above the game (window at its centre is notepad)' ($atCenter -eq $np.Pid) "(pid at centre=$atCenter, notepad pid=$($np.Pid), game pid=$($app7.Proc.Id))"
        $guard7 = Wait-LogLine -Log $log7 -Pattern '^GUARD parent_tool=notepad\.exe' -TimeoutSec 1 -SkipLines $skip
        Check 'S7c game logged GUARD parent_tool=notepad.exe' ($null -ne $guard7)
        Check 'S7c game process alive' (Test-Alive $app7)
        try {
            [E2EWin]::Screenshot((Join-Path $OutDir 'parent_tool.png'))
            Check 'S7c screenshot parent_tool.png saved' (Test-Path -LiteralPath (Join-Path $OutDir 'parent_tool.png'))
        } catch { Check 'S7c screenshot parent_tool.png saved' $false $_.Exception.Message }

        # d) typing goes to notepad, the game sees no keys
        if (Test-WindowForeground $np) {
            $keysBefore = Count-KeyLines $log7
            Assert-NotepadForegroundOrAbort $np 'S7d typing abc into notepad'
            [E2EWin]::TypeText('abc')
            Start-Sleep -Milliseconds 800
            $keysAfter = Count-KeyLines $log7
            Check 'S7d typing in notepad -> no new KEY lines in the game log' (($keysAfter - $keysBefore) -eq 0) "(new KEY lines=$($keysAfter - $keysBefore))"
        } else {
            Check 'S7d typing in notepad -> no new KEY lines in the game log' $false '(notepad not foreground, keys not sent)'
        }

        # e) close notepad without saving
        Stop-Notepad
        [void]$np.Proc.WaitForExit(3000)

        # f) lock resumes: game foreground within 2 s, keys swallowed again
        $back = Wait-AppForeground $app7 2
        Check 'S7f game is foreground again within 2 s after notepad closed' $back
        if ($back) {
            Start-Sleep -Milliseconds 400
            Assert-ForegroundOrAbort $app7 'S7f typing after notepad closed'
            $keysBefore = Count-KeyLines $log7
            [E2EWin]::TypeText('a')
            Start-Sleep -Milliseconds 500
            $keysAfter = Count-KeyLines $log7
            Check 'S7f key typed after notepad closed is swallowed (new KEY line)' (($keysAfter - $keysBefore) -ge 1) "(new KEY lines=$($keysAfter - $keysBefore))"
            Assert-StillLocked $app7 'S7f after typing'
        } else {
            Check 'S7f key typed after notepad closed is swallowed (new KEY line)' $false '(game not foreground, keys not sent)'
        }
        Stop-App $app7
        [void]$app7.Proc.WaitForExit(5000)
        Check 'S7 process exited after Stop-Process' $app7.Proc.HasExited

        # g) negative control: without the env var notepad must NOT stay in front
        Write-Host "-- negative control: no TOYBOX_E2E_PARENT_TOOL"
        $app7b = Start-App 's7b'
        $log7b = $app7b.Log
        $r7b = Wait-LogLine -Log $log7b -Pattern '^READY hwnd=0x' -TimeoutSec 20
        $p7b = Wait-LogLine -Log $log7b -Pattern '^STATE Playing' -TimeoutSec 10
        Check 'S7g READY and STATE Playing logged' (($null -ne $r7b) -and ($null -ne $p7b))
        if (($null -eq $r7b) -or ($null -eq $p7b)) { throw 'App did not reach Playing; aborting negative control' }
        Start-Sleep -Milliseconds 1000
        Assert-ForegroundOrAbort $app7b 'S7g start'
        $skip = Count-Lines $log7b
        $np2 = Start-Notepad
        Check 'S7g notepad started with a main window' ($null -ne $np2)
        if ($null -ne $np2) {
            [void][E2EWin]::ForceForeground($np2.Hwnd)
            $reclaimed = Wait-AppForeground $app7b 1.5
            Check 'S7g without the env var the game reclaims the foreground within 1.5 s' $reclaimed
            $g = Wait-LogLine -Log $log7b -Pattern '^GUARD fg=notepad\.exe' -TimeoutSec 1 -SkipLines $skip
            if ($null -eq $g) { Warn 'S7g no GUARD fg=notepad.exe line (guard may have reclaimed before notepad took focus)' }
            $parent7b = Wait-LogLine -Log $log7b -Pattern '^GUARD parent_tool=' -TimeoutSec 0.1 -SkipLines $skip
            Check 'S7g notepad not treated as a parent tool without the env var' ($null -eq $parent7b)
        }
    }
    finally {
        Remove-Item Env:\TOYBOX_E2E_PARENT_TOOL -ErrorAction SilentlyContinue
        Stop-Notepad
        Stop-App $app7
        Stop-App $app7b
    }
}
catch {
    $script:Fails++
    Write-Host "FAIL: unexpected error: $($_.Exception.Message)" -ForegroundColor Red
}
finally {
    try { Remove-Item Env:\TOYBOX_E2E_PARENT_TOOL -ErrorAction SilentlyContinue } catch { }
    try { Stop-Notepad } catch { }
    try { Release-Modifiers } catch { }
    foreach ($p in $script:Started) {
        try { if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } } catch { }
    }
    Write-Host ''
    Write-Host ("SUMMARY: {0} passed, {1} failed, {2} warnings" -f $script:Passes, $script:Fails, $script:Warns)
    if ($script:Fails -eq 0) { Write-Host 'RESULT: PASS' -ForegroundColor Green; $exitCode = 0 }
    else { Write-Host 'RESULT: FAIL' -ForegroundColor Red; $exitCode = 1 }
}
exit $exitCode
