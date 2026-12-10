using System;
using System.Collections;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Text.Json.Nodes;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace Altove.UiTests;

public readonly record struct WindowClient(int Width, int Height, uint Dpi);

public readonly record struct WindowBounds(int X, int Y, int Width, int Height);

public enum WindowHit
{
    Client = 1,
    Caption = 2,
    Minimize = 8,
    Maximize = 9,
    Top = 12,
    Close = 20,
}

// One disposable fixture per PowerShell worker. The job also owns Altove's helpers.
public sealed class PrivateDesktop : IDisposable
{
    private const uint DesktopReadObjects = 0x0001;
    private const uint DesktopAccess = 0x01ff;
    private const uint UserObjectName = 2;
    private const uint UseStandardHandles = 0x00000100;
    private const uint ExtendedStartupInfo = 0x00080000;
    private const uint UnicodeEnvironment = 0x00000400;
    private const uint CreateSuspended = 0x00000004;
    private const uint NoConsole = 0x08000000;
    private const uint TokenAssignPrimary = 0x0001;
    private const uint TokenDuplicate = 0x0002;
    private const uint TokenQuery = 0x0008;
    private const int TokenPrimary = 1;
    private const int SecurityImpersonation = 2;
    private const int TokenElevationType = 18;
    private const int TokenLinkedToken = 19;
    private const int TokenElevation = 20;
    private const int TokenElevationTypeFull = 2;
    private const int TokenElevationTypeLimited = 3;
    private const uint KillOnJobClose = 0x00002000;
    private const int ExtendedJobLimits = 9;
    private const int HandleListAttribute = 0x00020002;
    private const int JobListAttribute = 0x0002000d;
    private const uint ObjectSignaled = 0;
    private const uint WaitTimedOut = 258;
    private static readonly Guid AppUserModelProperties = new("9f4c2855-9f79-4b39-a8d0-e1d42de1d5f3");

    private IntPtr desktop;
    private SafeFileHandle job;
    private SafeFileHandle process;
    private bool disposed;
    private readonly string artifactDirectory;
    private readonly bool useLinkedLimitedToken;

    public string DesktopName { get; }
    public string InputDesktopBefore { get; }
    public string PreferencesPath { get; }
    public string StandardOutputPath { get; private set; }
    public string StandardErrorPath { get; private set; }
    public IntPtr DesktopHandle => desktop;
    public uint ProcessId { get; private set; }

    public PrivateDesktop(string executable, string folder, string caseDirectory, string settingsJson,
        bool allowExplorerMigration = false, IReadOnlyDictionary<string, string> extraEnvironment = null,
        bool selectItem = false, string isolatedProfile = null, bool searchBenchmark = false,
        bool useLinkedLimitedToken = false)
    {
        string directory = Path.GetFullPath(caseDirectory);
        artifactDirectory = directory;
        this.useLinkedLimitedToken = useLinkedLimitedToken;
        Directory.CreateDirectory(directory);
        string copy = Path.Combine(directory, "altove.exe");
        File.Copy(Path.GetFullPath(executable), copy);

        string profile = isolatedProfile ?? Path.Combine(directory, "local-app-data");
        string temporary = Path.Combine(directory, "tmp");
        Directory.CreateDirectory(temporary);
        PreferencesPath = Path.Combine(profile, "Altove", "settings.json");
        Directory.CreateDirectory(Path.GetDirectoryName(PreferencesPath));
        if (!allowExplorerMigration)
        {
            string seed = string.IsNullOrEmpty(settingsJson)
                ? (File.Exists(PreferencesPath) ? File.ReadAllText(PreferencesPath) : "{\"version\":1}")
                : settingsJson;
            var fixture = JsonNode.Parse(seed).AsObject();
            fixture["explorer_migration"] = new JsonObject { ["never_show"] = true };
            settingsJson = fixture.ToJsonString();
        }
        if (!string.IsNullOrEmpty(settingsJson))
            File.WriteAllText(PreferencesPath, settingsJson, new UTF8Encoding(false));
        // Drive-wide searches ignore their own cache tree. Keep perf telemetry there so
        // timed writes from the executable do not feed new work to the C: watcher.
        string logs = searchBenchmark
            ? Directory.CreateDirectory(Path.Combine(profile, "Altove", "search-cache", "ui-benchmark-" + Guid.NewGuid().ToString("N"))).FullName
            : directory;
        StandardOutputPath = Path.Combine(logs, "stdout.log");
        StandardErrorPath = Path.Combine(logs, "stderr.log");

        InputDesktopBefore = ActiveInputDesktop();
        string name = "AltoveTest-" + Guid.NewGuid().ToString("N");
        DesktopName = ObjectName(GetProcessWindowStation()) + "\\" + name;
        try
        {
            desktop = CreateDesktopW(name, IntPtr.Zero, IntPtr.Zero, 0, DesktopAccess, IntPtr.Zero);
            if (desktop == IntPtr.Zero)
                throw LastError("CreateDesktopW");

            job = CreateJobObjectW(IntPtr.Zero, null);
            if (job.IsInvalid)
                throw LastError("CreateJobObjectW");
            var limits = new JobLimits { Basic = new BasicJobLimits { Flags = KillOnJobClose } };
            if (!SetInformationJobObject(job, ExtendedJobLimits, ref limits, (uint)Marshal.SizeOf<JobLimits>()))
                throw LastError("SetInformationJobObject");

            var info = Launch(copy, folder, directory, profile, temporary,
                extraEnvironment: extraEnvironment, selectItem: selectItem);
            using var thread = new SafeFileHandle(info.Thread, true);
            process = new SafeFileHandle(info.Process, true);
            ProcessId = info.ProcessId;
        }
        catch
        {
            Dispose();
            throw;
        }
    }

    public static string ActiveInputDesktop()
    {
        IntPtr handle = OpenInputDesktop(0, false, DesktopReadObjects);
        if (handle == IntPtr.Zero)
            throw LastError("OpenInputDesktop");
        try { return ObjectName(handle); }
        finally { CloseDesktop(handle); }
    }

    public string ReadStandardError()
    {
        using var file = new FileStream(StandardErrorPath, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
        using var reader = new StreamReader(file, Encoding.UTF8);
        return reader.ReadToEnd();
    }

    public void LaunchAnother(string folder, bool selectItem = false)
    {
        ThrowIfDisposed();
        string directory = Path.GetDirectoryName(StandardOutputPath);
        string profile = Path.GetDirectoryName(Path.GetDirectoryName(PreferencesPath));
        string logName = "launcher-" + Guid.NewGuid().ToString("N");
        var launch = Launch(Path.Combine(directory, "altove.exe"), folder, directory, profile,
            Path.Combine(directory, "tmp"), logName, selectItem: selectItem);
        using var thread = new SafeFileHandle(launch.Thread, true);
        using var launcher = new SafeFileHandle(launch.Process, true);
        if (WaitForSingleObject(launcher, 6000) != ObjectSignaled)
            throw new TimeoutException("The additional launch did not hand off to the original Altove process.");
        if (!GetExitCodeProcess(launcher, out uint code) || code != 0)
            throw new InvalidOperationException("The additional launch failed. See " + Path.Combine(directory, logName + ".stderr.log"));
    }

    public void VerifyAnotherExecutableLaunchesSeparately(string folder)
    {
        ThrowIfDisposed();
        string copyDirectory = Directory.CreateDirectory(Path.Combine(artifactDirectory, "other-executable")).FullName;
        string copy = Path.Combine(copyDirectory, "altove.exe");
        File.Copy(Path.Combine(artifactDirectory, "altove.exe"), copy);
        string profile = Path.GetDirectoryName(Path.GetDirectoryName(PreferencesPath));
        var launch = Launch(copy, folder, copyDirectory, profile, Path.Combine(artifactDirectory, "tmp"),
            logName: "second-build");
        using var thread = new SafeFileHandle(launch.Thread, true);
        using var otherProcess = new SafeFileHandle(launch.Process, true);
        var timer = Stopwatch.StartNew();
        while (timer.ElapsedMilliseconds < 10000)
        {
            foreach (var window in Windows(includeChildProcesses: true))
            {
                GetWindowThreadProcessId(window, out uint pid);
                if (pid != launch.ProcessId || !HasClass(window, "Zed::Window"))
                    continue;
                Post(window, 0x0010, 0, 0); // WM_CLOSE
                if (WaitForSingleObject(otherProcess, 6000) != ObjectSignaled)
                    throw new TimeoutException("The second executable did not close its own window.");
                return;
            }
            if (WaitForSingleObject(otherProcess, 25) == ObjectSignaled)
                throw new InvalidOperationException("The second executable exited before opening its own window.");
        }
        throw new TimeoutException("The second executable did not open its own window.");
    }

    public void RestartAfterExit(string folder)
    {
        ThrowIfDisposed();
        if (WaitForSingleObject(process, 0) != ObjectSignaled)
            throw new InvalidOperationException("Altove must exit before restarting the private fixture.");
        string profile = Path.GetDirectoryName(Path.GetDirectoryName(PreferencesPath));
        string logDirectory = Path.GetDirectoryName(StandardOutputPath);
        string logName = "restart-" + Guid.NewGuid().ToString("N");
        StandardOutputPath = Path.Combine(logDirectory, logName + ".stdout.log");
        StandardErrorPath = Path.Combine(logDirectory, logName + ".stderr.log");
        var launch = Launch(Path.Combine(artifactDirectory, "altove.exe"), folder, artifactDirectory,
            profile, Path.Combine(artifactDirectory, "tmp"));
        using var thread = new SafeFileHandle(launch.Thread, true);
        process.Dispose();
        process = new SafeFileHandle(launch.Process, true);
        ProcessId = launch.ProcessId;
    }

    public IntPtr WaitForWindow(string expectedTitle = null, int timeoutMs = 10000)
    {
        var timer = Stopwatch.StartNew();
        do
        {
            var window = FindWindow(expectedTitle);
            if (window != IntPtr.Zero)
                return window;
            if (WaitForSingleObject(process, 0) == ObjectSignaled)
                throw new InvalidOperationException($"Altove exited before its window appeared ({ExitCode()}). See {StandardErrorPath}");
            Thread.Sleep(25);
        } while (timer.ElapsedMilliseconds < timeoutMs);
        throw new TimeoutException($"Altove window '{expectedTitle ?? "(any title)"}' did not appear. See {StandardErrorPath}");
    }

    public IntPtr FindWindow(string expectedTitle = null)
    {
        ThrowIfDisposed();
        foreach (var window in Windows())
        {
            var title = new StringBuilder(512);
            GetWindowTextW(window, title, title.Capacity);
            if (title.Length != 0 && (expectedTitle == null || title.ToString() == expectedTitle))
                return window;
        }
        return IntPtr.Zero;
    }

    public IReadOnlyList<IntPtr> Windows(bool includeChildProcesses = false)
    {
        ThrowIfDisposed();
        var windows = new List<IntPtr>();
        bool enumerated = EnumDesktopWindows(desktop, (window, _) =>
        {
            GetWindowThreadProcessId(window, out uint pid);
            if (IsWindowVisible(window) && (pid == ProcessId || (includeChildProcesses && InJob(pid))))
                windows.Add(window);
            return true;
        }, IntPtr.Zero);
        if (!enumerated && Marshal.GetLastWin32Error() != 0)
            throw LastError("EnumDesktopWindows");
        return windows;
    }

    public IntPtr FindNativeMenu() =>
        Windows(includeChildProcesses: true).FirstOrDefault(window => HasClass(window, "#32768"));

    public IntPtr FindThemedMenu(IntPtr owner)
    {
        RequireOwnedWindow(owner);
        return Windows().FirstOrDefault(window => GetWindow(window, 4) == owner); // GW_OWNER
    }

    public IReadOnlyList<IntPtr> ThemedMenus(IntPtr owner)
    {
        RequireOwnedWindow(owner);
        bool BelongsTo(IntPtr window)
        {
            for (IntPtr parent = GetWindow(window, 4); parent != IntPtr.Zero; parent = GetWindow(parent, 4))
                if (parent == owner)
                    return true;
            return false;
        }
        return Windows().Where(window => HasClass(window, "Zed::Window") && BelongsTo(window)).ToArray();
    }

    public (int[] Pids, long WorkingSetBytes) BackgroundHelpers()
    {
        ThrowIfDisposed();
        var pids = new List<int>();
        long workingSet = 0;
        foreach (var candidate in Process.GetProcessesByName("altove"))
        {
            using var helper = candidate;
            if (helper.Id == ProcessId || !InJob((uint)helper.Id) || helper.HasExited)
                continue;
            try
            {
                long bytes = helper.WorkingSet64;
                pids.Add(helper.Id);
                workingSet += bytes;
            }
            catch (InvalidOperationException) when (helper.HasExited)
            {
                // Ignore a helper that terminated while sampling it.
            }
        }
        return (pids.ToArray(), workingSet);
    }

    public void StopBackgroundHelpers()
    {
        ThrowIfDisposed();
        foreach (var candidate in Process.GetProcessesByName("altove"))
        {
            using var helper = candidate;
            if (helper.Id == ProcessId || !InJob((uint)helper.Id) || helper.HasExited)
                continue;
            try
            {
                helper.Kill();
                if (!helper.WaitForExit(1000))
                    throw new TimeoutException("The private Altove helper did not stop.");
            }
            catch (InvalidOperationException) when (helper.HasExited)
            {
                // The previous session closed before its helper could be stopped.
            }
        }
    }

    public IReadOnlyList<IntPtr> ExplorerWindows() =>
        Windows().Where(window => HasClass(window, "Zed::Window") && GetWindow(window, 4) == IntPtr.Zero).ToArray();

    public string Title(IntPtr window)
    {
        RequireOwnedWindow(window);
        var title = new StringBuilder(512);
        GetWindowTextW(window, title, title.Capacity);
        return title.ToString();
    }

    public void DismissNativeMenu(IntPtr menu)
    {
        var windows = Windows(includeChildProcesses: true);
        if (!windows.Contains(menu) || !HasClass(menu, "#32768"))
            throw new ArgumentException("Expected the native menu on this fixture's private desktop", nameof(menu));

        GetWindowThreadProcessId(menu, out uint menuProcess);
        foreach (var window in windows)
        {
            GetWindowThreadProcessId(window, out uint pid);
            if (pid == menuProcess && HasClass(window, "AltoveNativeMenuOwner"))
            {
                Post(window, 0x001f, 0, 0); // WM_CANCELMODE
                return;
            }
        }
        throw new InvalidOperationException("The native menu owner is unavailable on this fixture's private desktop");
    }

    public WindowClient Client(IntPtr window)
    {
        RequireOwnedWindow(window);
        return WithPhysicalCoordinates(() =>
        {
            if (!GetClientRect(window, out var rect))
                throw LastError("GetClientRect");
            uint dpi = GetDpiForWindow(window);
            return new WindowClient(rect.Right - rect.Left, rect.Bottom - rect.Top, dpi == 0 ? 96 : dpi);
        });
    }

    public VisualFrame CaptureWindowIcon(IntPtr window, bool large)
    {
        uint dpi = Client(window).Dpi;
        if (SendMessageTimeoutW(window, 0x007f, new UIntPtr(large ? 1u : 0u), new IntPtr(dpi),
            0x0002, 1000, out IntPtr icon) == IntPtr.Zero)
            throw LastError("WM_GETICON");
        if (icon == IntPtr.Zero)
            throw new InvalidOperationException("The app has not published its window icon.");
        return VisualCapture.CaptureIcon(icon, (int)((dpi * (large ? 32 : 16) + 48) / 96));
    }

    public (string AppId, string Command, string Icon, string DisplayName) TaskbarRelaunch(IntPtr window)
    {
        const uint relaunchCommand = 2, relaunchIcon = 3, relaunchDisplayName = 4, appId = 5;
        RequireOwnedWindow(window);
        Guid iid = typeof(IPropertyStore).GUID;
        Marshal.ThrowExceptionForHR(SHGetPropertyStoreForWindow(window, in iid, out var store));
        try
        {
            string Read(uint propertyId)
            {
                var key = new PropertyKey { Format = AppUserModelProperties, Id = propertyId };
                int result = store.GetValue(in key, out PropertyValue value);
                try
                {
                    Marshal.ThrowExceptionForHR(result);
                    return value.Type == 31 ? Marshal.PtrToStringUni(value.String) : null; // VT_LPWSTR
                }
                finally { PropVariantClear(ref value); }
            }

            string name = Read(relaunchDisplayName);
            if (name?.StartsWith('@') == true)
            {
                var displayName = new StringBuilder(260);
                Marshal.ThrowExceptionForHR(SHLoadIndirectString(name, displayName,
                    (uint)displayName.Capacity, IntPtr.Zero));
                name = displayName.ToString();
            }
            return (Read(appId), Read(relaunchCommand), Read(relaunchIcon), name);
        }
        finally { Marshal.ReleaseComObject(store); }
    }

    public void CloseWindow(IntPtr window)
    {
        RequireOwnedWindow(window);
        Post(window, 0x0010, 0, 0); // WM_CLOSE
    }

    public void Click(IntPtr window, int clientX, int clientY, bool right = false)
    {
        RequireClientPoint(window, clientX, clientY);
        int point = PackedPoint(clientX, clientY);
        Post(window, 0x0200, 0, point); // WM_MOUSEMOVE
        Post(window, right ? 0x0204u : 0x0201u, right ? 2u : 1u, point);
        Post(window, right ? 0x0205u : 0x0202u, 0, point);
    }

    public void ShiftClick(IntPtr window, int clientX, int clientY)
    {
        RequireClientPoint(window, clientX, clientY);
        int point = PackedPoint(clientX, clientY);
        WithPrivateModifier(window, 0x10, 0xa0, () => // VK_SHIFT / VK_LSHIFT
        {
            Send(window, 0x0200, point, 4); // WM_MOUSEMOVE, MK_SHIFT
            Send(window, 0x0201, point, 5); // WM_LBUTTONDOWN, MK_SHIFT | MK_LBUTTON
            Send(window, 0x0202, point, 4); // WM_LBUTTONUP, MK_SHIFT
        });
    }

    public void ControlWheel(IntPtr window, int clientX, int clientY, short delta)
    {
        RequireClientPoint(window, clientX, clientY);
        int screenPoint = PackedScreenPoint(window, clientX, clientY);
        WithPrivateModifier(window, 0x11, 0xa2, () => // VK_CONTROL / VK_LCONTROL
        {
            Send(window, 0x0200, PackedPoint(clientX, clientY), 8); // WM_MOUSEMOVE, MK_CONTROL
            Send(window, 0x020a, screenPoint, unchecked((uint)(delta << 16)) | 8);
        });
    }

    public void MiddleClick(IntPtr window, int clientX, int clientY)
    {
        RequireClientPoint(window, clientX, clientY);
        int point = PackedPoint(clientX, clientY);
        Post(window, 0x0200, 0, point);
        Post(window, 0x0207, 0x10, point); // WM_MBUTTONDOWN, MK_MBUTTON
        Post(window, 0x0208, 0, point);
    }

    private void WithPrivateModifier(IntPtr window, int genericKey, int leftKey, Action action)
    {
        uint targetThread = GetWindowThreadProcessId(window, out _);
        Exception failure = null;
        var worker = new Thread(() =>
        {
            try
            {
                if (!SetThreadDesktop(desktop))
                    throw LastError("SetThreadDesktop");
                uint sourceThread = GetCurrentThreadId();
                var previous = new byte[256];
                GetKeyboardState(previous); // Initialize the private thread's input queue.
                if (!AttachThreadInput(sourceThread, targetThread, true))
                    throw LastError("AttachThreadInput");
                try
                {
                    if (!GetKeyboardState(previous))
                        throw LastError("GetKeyboardState");
                    var modified = (byte[])previous.Clone();
                    modified[genericKey] |= 0x80;
                    modified[leftKey] |= 0x80;
                    if (!SetKeyboardState(modified))
                        throw LastError("SetKeyboardState");
                    try
                    {
                        action();
                    }
                    finally
                    {
                        SetKeyboardState(previous);
                    }
                }
                finally
                {
                    AttachThreadInput(sourceThread, targetThread, false);
                }
            }
            catch (Exception error)
            {
                failure = error;
            }
        }) { IsBackground = true };
        worker.Start();
        if (!worker.Join(5000))
            throw new TimeoutException("The private modifier input did not complete.");
        if (failure != null)
            throw new InvalidOperationException("The private modifier input failed.", failure);
    }

    public void MovePointer(IntPtr window, int clientX, int clientY)
    {
        RequireClientPoint(window, clientX, clientY);
        Post(window, 0x0200, 0, PackedPoint(clientX, clientY));
    }

    public void Drag(IntPtr window, int fromX, int fromY, int toX, int toY, Action beforeRelease = null)
    {
        RequireClientPoint(window, fromX, fromY);
        if (toX is < short.MinValue or > short.MaxValue || toY is < short.MinValue or > short.MaxValue)
            throw new ArgumentOutOfRangeException(nameof(toX));
        Point screenOrigin = WithPhysicalCoordinates(() =>
        {
            var point = new Point();
            if (!ClientToScreen(window, ref point))
                throw LastError("ClientToScreen");
            return point;
        });
        int CurrentPoint(int x, int y) => WithPhysicalCoordinates(() =>
        {
            var point = new Point { X = screenOrigin.X + x, Y = screenOrigin.Y + y };
            if (!ScreenToClient(window, ref point))
                throw LastError("ScreenToClient");
            return PackedPoint(point.X, point.Y);
        });
        int start = PackedPoint(fromX, fromY);
        Send(window, 0x0200, start);
        Send(window, 0x0201, start, 1);
        try
        {
            for (int step = 1; step <= 5; step++)
            {
                int x = fromX + (toX - fromX) * step / 5;
                int y = fromY + (toY - fromY) * step / 5;
                Send(window, 0x0200, CurrentPoint(x, y), 1);
                Thread.Sleep(35);
            }
            beforeRelease?.Invoke();
        }
        finally
        {
            Send(window, 0x0202, CurrentPoint(toX, toY));
        }
    }

    public void OffsetWindow(IntPtr window, int deltaX, int deltaY)
    {
        RequireOwnedWindow(window);
        WithPhysicalCoordinates(() =>
        {
            if (!GetWindowRect(window, out Rect bounds))
                throw LastError("GetWindowRect");
            const uint preserveSizeOrderAndActivation = 0x0001 | 0x0004 | 0x0010;
            if (!SetWindowPos(window, IntPtr.Zero, bounds.Left + deltaX, bounds.Top + deltaY,
                0, 0, preserveSizeOrderAndActivation))
                throw LastError("SetWindowPos");
            return true;
        });
    }

    public void ResizeWindow(IntPtr window, int width, int height)
    {
        RequireOwnedWindow(window);
        WithPhysicalCoordinates(() =>
        {
            const uint preservePositionOrderAndActivation = 0x0002 | 0x0004 | 0x0010;
            if (!SetWindowPos(window, IntPtr.Zero, 0, 0, width, height, preservePositionOrderAndActivation))
                throw LastError("SetWindowPos");
            return true;
        });
    }

    public void DragBetweenWindows(IntPtr from, int fromX, int fromY, IntPtr to, int toX, int toY)
    {
        RequireClientPoint(to, toX, toY);
        Point target = WithPhysicalCoordinates(() =>
        {
            var point = new Point { X = toX, Y = toY };
            var origin = new Point();
            if (!ClientToScreen(to, ref point) || !ClientToScreen(from, ref origin))
                throw LastError("ClientToScreen");
            return new Point { X = point.X - origin.X, Y = point.Y - origin.Y };
        });
        Drag(from, fromX, fromY, target.X, target.Y);
    }

    public void DragToNativeTarget(IntPtr source, int fromX, int fromY,
        NativeDropTarget target, int screenX, int screenY, bool outsideImmediately = false)
    {
        RequireClientPoint(source, fromX, fromY);
        GetWindowThreadProcessId(target.Window, out uint ownerPid);
        if (ownerPid == 0 || ownerPid == ProcessId)
            throw new InvalidOperationException("The OLE receiver must belong to a different process.");
        var sourceBounds = Bounds(source);
        if (screenX >= sourceBounds.X && screenX < sourceBounds.X + sourceBounds.Width
            && screenY >= sourceBounds.Y && screenY < sourceBounds.Y + sourceBounds.Height)
            throw new InvalidOperationException("The OLE drop point must be outside Altove.");
        var inside = new Point { X = fromX + 20, Y = fromY };
        RequireClientPoint(source, inside.X, inside.Y);
        int PointIn(IntPtr window) => WithPhysicalCoordinates(() =>
        {
            var point = new Point { X = screenX, Y = screenY };
            if (!ScreenToClient(window, ref point)) throw LastError("ScreenToClient");
            return PackedPoint(point.X, point.Y);
        });
        uint sourceThread = GetWindowThreadProcessId(source, out _);
        int previousEnters = target.EnterCount;
        int previousDrops = target.DropCount;
        WithPrivateModifier(source, 0x01, 0x01, () => // VK_LBUTTON in the shared private input queue
        {
            var capture = IntPtr.Zero;
            bool released = false;
            int start = PackedPoint(fromX, fromY);
            Send(source, 0x0200, start);
            Send(source, 0x0201, start, 1);
            try
            {
                if (!outsideImmediately) Send(source, 0x0200, PackedPoint(inside.X, inside.Y), 1);
                Post(source, 0x0200, 1, PointIn(source));
                var timer = Stopwatch.StartNew();
                do
                {
                    var info = new GuiThreadInfo { Size = (uint)Marshal.SizeOf<GuiThreadInfo>() };
                    if (GetGUIThreadInfo(sourceThread, ref info) && info.Capture != source && info.Capture != IntPtr.Zero)
                    {
                        capture = info.Capture;
                        break;
                    }
                    Thread.Sleep(15);
                } while (timer.ElapsedMilliseconds < 1800);
                if (capture == IntPtr.Zero) throw new InvalidOperationException("Dragging outside Altove did not start native OLE capture.");

                // OLE's modal capture window receives the rest of the gesture. The private desktop
                // cannot feed physical input, so post the same messages to that window directly.
                int destination = PointIn(capture);
                Post(capture, 0x0200, 1, destination);
                WaitForReceiver(() => target.EnterCount > previousEnters, "OLE did not enter the external target.");
                Post(capture, 0x0202, 0, destination);
                released = true;
                WaitForReceiver(() => target.DropCount > previousDrops, "OLE did not drop onto the external target.");
            }
            finally
            {
                if (!released)
                {
                    IntPtr receiver = capture == IntPtr.Zero ? source : capture;
                    try { Post(receiver, 0x0202, 0, PointIn(receiver)); }
                    catch (Win32Exception) { }
                }
            }
        });

        static void WaitForReceiver(Func<bool> received, string error)
        {
            var timer = Stopwatch.StartNew();
            do
            {
                if (received()) return;
                Thread.Sleep(15);
            } while (timer.ElapsedMilliseconds < 1000);
            throw new InvalidOperationException(error);
        }
    }

    public void NavigationButton(IntPtr window, int x, int y, bool forward)
    {
        RequireClientPoint(window, x, y);
        uint button = (forward ? 2u : 1u) << 16;
        int point = PackedPoint(x, y);
        Post(window, 0x020b, button, point); // WM_XBUTTONDOWN
        Post(window, 0x020c, button, point); // WM_XBUTTONUP
    }

    public WindowBounds Bounds(IntPtr window)
    {
        RequireOwnedWindow(window);
        return WithPhysicalCoordinates(() =>
        {
            if (!GetWindowRect(window, out var rect))
                throw LastError("GetWindowRect");
            return new WindowBounds(rect.Left, rect.Top, rect.Right - rect.Left, rect.Bottom - rect.Top);
        });
    }

    public (int X, int Y) ScreenCoordinates(IntPtr window, int clientX, int clientY)
    {
        RequireOwnedWindow(window);
        return WithPhysicalCoordinates(() =>
        {
            var point = new Point { X = clientX, Y = clientY };
            if (!ClientToScreen(window, ref point))
                throw LastError("ClientToScreen");
            return (point.X, point.Y);
        });
    }

    public WindowBounds WorkAreaAt(int x, int y) => WithPhysicalCoordinates(() =>
    {
        const uint nearestMonitor = 2;
        var monitor = MonitorFromPoint(new Point { X = x, Y = y }, nearestMonitor);
        var info = new MonitorInfo { Size = Marshal.SizeOf<MonitorInfo>() };
        if (monitor == IntPtr.Zero || !GetMonitorInfoW(monitor, ref info))
            throw LastError("GetMonitorInfoW");
        return new WindowBounds(info.Work.Left, info.Work.Top,
            info.Work.Right - info.Work.Left, info.Work.Bottom - info.Work.Top);
    });

    public void DragRight(IntPtr window, int clientX, int clientY, int offsetX, int offsetY)
    {
        RequireClientPoint(window, clientX, clientY);
        RequireClientPoint(window, clientX + offsetX, clientY + offsetY);
        int start = PackedPoint(clientX, clientY);
        int end = PackedPoint(clientX + offsetX, clientY + offsetY);
        Send(window, 0x0204, start, 2); // WM_RBUTTONDOWN, MK_RBUTTON
        try
        {
            Send(window, 0x0200, end, 2); // WM_MOUSEMOVE, MK_RBUTTON
        }
        finally
        {
            // The pointer ends at the same client coordinates if the window moves with it.
            Send(window, 0x0205, start); // WM_RBUTTONUP
        }
    }

    public int TopFrameHeight(IntPtr window)
    {
        RequireOwnedWindow(window);
        return WithPhysicalCoordinates(() =>
        {
            if (!GetWindowRect(window, out var rect))
                throw LastError("GetWindowRect");
            var clientOrigin = new Point();
            if (!ClientToScreen(window, ref clientOrigin))
                throw LastError("ClientToScreen");
            return clientOrigin.Y - rect.Top;
        });
    }

    public WindowHit HitTest(IntPtr window, int clientX, int clientY, bool primeMouse = true)
    {
        RequireClientPoint(window, clientX, clientY);
        if (primeMouse)
        {
            // GPUI 0.2.2 uses the last mouse position for its window control hitboxes.
            Send(window, 0x0200, PackedPoint(clientX, clientY)); // WM_MOUSEMOVE
        }
        return (WindowHit)Send(window, 0x0084, PackedScreenPoint(window, clientX, clientY)); // WM_NCHITTEST
    }

    public void ClickNonClient(IntPtr window, int clientX, int clientY, WindowHit hit, bool doubleClick = false)
    {
        RequireClientPoint(window, clientX, clientY);
        int point = PackedScreenPoint(window, clientX, clientY);
        Post(window, doubleClick ? 0x00a3u : 0x00a1u, (uint)hit, point);
        Post(window, 0x00a2, (uint)hit, point); // WM_NCLBUTTONUP
    }

    public bool IsMaximized(IntPtr window)
    {
        RequireOwnedWindow(window);
        return IsZoomed(window);
    }

    public bool IsMinimized(IntPtr window)
    {
        RequireOwnedWindow(window);
        return IsIconic(window);
    }

    public void Restore(IntPtr window)
    {
        RequireOwnedWindow(window);
        Post(window, 0x0112, 0xf120, 0); // WM_SYSCOMMAND / SC_RESTORE
    }

    public void Wheel(IntPtr window, int clientX, int clientY, int delta, bool horizontal = false)
    {
        RequireClientPoint(window, clientX, clientY);
        if (delta is < short.MinValue or > short.MaxValue)
            throw new ArgumentOutOfRangeException(nameof(delta));
        Post(window, 0x0200, 0, PackedPoint(clientX, clientY));
        Post(window, horizontal ? 0x020eu : 0x020au, unchecked((uint)(delta << 16)),
            PackedScreenPoint(window, clientX, clientY));
    }

    public void TypeText(IntPtr window, string text)
    {
        RequireOwnedWindow(window);
        foreach (char unit in text)
            Post(window, 0x0102, unit, 1); // WM_CHAR, one UTF-16 unit
    }

    public void BeginComposition(IntPtr window)
    {
        RequireOwnedWindow(window);
        Post(window, 0x010d, 0, 0); // WM_IME_STARTCOMPOSITION
    }

    public void CancelComposition(IntPtr window)
    {
        RequireOwnedWindow(window);
        Post(window, 0x010f, 0, 0); // WM_IME_COMPOSITION with no composition string
        Post(window, 0x010e, 0, 0); // WM_IME_ENDCOMPOSITION
    }

    public void Key(IntPtr window, int vk)
    {
        RequireOwnedWindow(window);
        if (vk is < 1 or > 254)
            throw new ArgumentOutOfRangeException(nameof(vk));
        Post(window, 0x0100, (uint)vk, 1); // WM_KEYDOWN
        Post(window, 0x0101, (uint)vk, unchecked((int)0xc0000001));
    }

    public void Chord(IntPtr window, ConsoleModifiers modifier, int vk)
    {
        RequireOwnedWindow(window);
        var (primary, left) = modifier switch
        {
            ConsoleModifiers.Alt => (0x12, 0xa4),
            ConsoleModifiers.Control => (0x11, 0xa2),
            ConsoleModifiers.Shift => (0x10, 0xa0),
            _ => throw new ArgumentOutOfRangeException(nameof(modifier))
        };
        WithPrivateModifier(window, primary, left, () =>
        {
            bool alt = modifier == ConsoleModifiers.Alt;
            int context = alt ? 0x20000000 : 0;
            Send(window, alt ? 0x0104u : 0x0100u, context | 1, (uint)vk);
            Send(window, alt ? 0x0105u : 0x0101u, unchecked((int)0xc0000001) | context, (uint)vk);
        });
    }

    public int Close(int timeoutMs = 5000)
    {
        ThrowIfDisposed();
        if (timeoutMs < 0)
            throw new ArgumentOutOfRangeException(nameof(timeoutMs));
        var window = FindWindow();
        if (window != IntPtr.Zero)
            Post(window, 0x0010, 0, 0); // WM_CLOSE
        uint waited = WaitForSingleObject(process, (uint)timeoutMs);
        if (waited == WaitTimedOut)
            throw new TimeoutException($"Altove did not exit after WM_CLOSE. See {StandardErrorPath}");
        if (waited != ObjectSignaled)
            throw LastError("WaitForSingleObject");
        int code = ExitCode();
        if (ActiveInputDesktop() != InputDesktopBefore)
            throw new InvalidOperationException("The input desktop changed during the test");
        return code;
    }

    public void Dispose()
    {
        if (disposed)
            return;
        disposed = true;
        // Close the job before the desktop to clean up Altove and its helper on timeouts.
        job?.Dispose();
        if (process != null && !process.IsInvalid)
        {
            WaitForSingleObject(process, 3000);
            process.Dispose();
        }
        if (desktop != IntPtr.Zero)
        {
            CloseDesktop(desktop);
            desktop = IntPtr.Zero;
        }
    }

    private ProcessInfo Launch(string executable, string folder, string directory, string profile, string temporary,
        string logName = null, IReadOnlyDictionary<string, string> extraEnvironment = null, bool selectItem = false)
    {
        using var input = OpenHandle("NUL", 0x80000000, 3); // GENERIC_READ, OPEN_EXISTING
        string outputPath = logName == null ? StandardOutputPath : Path.Combine(directory, logName + ".stdout.log");
        string errorPath = logName == null ? StandardErrorPath : Path.Combine(directory, logName + ".stderr.log");
        using var output = OpenHandle(outputPath, 0x40000000, 1); // GENERIC_WRITE, CREATE_NEW
        using var error = OpenHandle(errorPath, 0x40000000, 1);
        var standardHandles = new[] { input.DangerousGetHandle(), output.DangerousGetHandle(), error.DangerousGetHandle() };
        var jobs = new[] { job.DangerousGetHandle() };
        var environment = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (DictionaryEntry variable in Environment.GetEnvironmentVariables())
            environment[(string)variable.Key] = (string)variable.Value;
        environment["LOCALAPPDATA"] = profile;
        environment["TEMP"] = temporary;
        environment["TMP"] = temporary;
        environment["ALTOVE_PERF"] = "1";
        environment["ALTOVE_UI_TEST_DESKTOP"] = DesktopName;
        if (extraEnvironment != null)
            foreach (var item in extraEnvironment)
                environment[item.Key] = item.Value;
        var block = new StringBuilder();
        foreach (var variable in environment)
            block.Append(variable.Key).Append('=').Append(variable.Value).Append('\0');
        block.Append('\0');
        var command = new StringBuilder(QuotePath(executable));
        if (selectItem)
            command.Append(" --select");
        if (!string.IsNullOrEmpty(folder))
            command.Append(' ').Append(QuotePath(Path.GetFullPath(folder)));

        IntPtr bytes = IntPtr.Zero;
        InitializeProcThreadAttributeList(IntPtr.Zero, 2, 0, ref bytes);
        if (bytes == IntPtr.Zero)
            throw LastError("InitializeProcThreadAttributeList (size)");
        IntPtr attributes = Marshal.AllocHGlobal(bytes);
        IntPtr env = IntPtr.Zero;
        bool initialized = false;
        var handlePin = default(GCHandle);
        var jobPin = default(GCHandle);
        try
        {
            if (!InitializeProcThreadAttributeList(attributes, 2, 0, ref bytes))
                throw LastError("InitializeProcThreadAttributeList");
            initialized = true;
            handlePin = GCHandle.Alloc(standardHandles, GCHandleType.Pinned);
            jobPin = GCHandle.Alloc(jobs, GCHandleType.Pinned);
            SetAttribute(attributes, HandleListAttribute, handlePin, standardHandles.Length);
            SetAttribute(attributes, JobListAttribute, jobPin, jobs.Length);
            env = Marshal.StringToHGlobalUni(block.ToString());
            var startup = new StartupInfoEx
            {
                Info = new StartupInfo
                {
                    Size = Marshal.SizeOf<StartupInfoEx>(),
                    Desktop = DesktopName,
                    Flags = UseStandardHandles,
                    Input = standardHandles[0],
                    Output = standardHandles[1],
                    Error = standardHandles[2],
                },
                Attributes = attributes,
            };
            const uint flags = ExtendedStartupInfo | UnicodeEnvironment | NoConsole;
            if (useLinkedLimitedToken)
                return LaunchAsLinkedLimitedUser(executable, command, flags, env, directory, ref startup);
            if (!CreateProcessW(executable, command, IntPtr.Zero, IntPtr.Zero, true, flags,
                env, directory, ref startup, out var result))
                throw LastError("CreateProcessW on private desktop");
            return result;
        }
        finally
        {
            if (initialized)
                DeleteProcThreadAttributeList(attributes);
            if (handlePin.IsAllocated)
                handlePin.Free();
            if (jobPin.IsAllocated)
                jobPin.Free();
            Marshal.FreeHGlobal(attributes);
            Marshal.FreeHGlobal(env);
        }
    }

    private static ProcessInfo LaunchAsLinkedLimitedUser(string executable, StringBuilder command, uint flags,
        IntPtr environment, string directory, ref StartupInfoEx startup)
    {
        using var caller = QueryProcessToken(GetCurrentProcess());
        if (ReadTokenFlag(caller, TokenElevationType) != TokenElevationTypeFull)
            throw new InvalidOperationException("The directory control needs an elevated split token with a linked limited token.");

        if (!GetTokenInformation(caller, TokenLinkedToken, out IntPtr linkedHandle, IntPtr.Size, out _))
            throw LastError("GetTokenInformation (linked token)");
        using var linked = new SafeAccessTokenHandle(linkedHandle);
        using var callerIdentity = new WindowsIdentity(caller.DangerousGetHandle());
        SecurityIdentifier callerSid = callerIdentity.User;
        RequireLimitedToken(linked, callerSid);
        if (!DuplicateTokenEx(linked, TokenAssignPrimary | TokenDuplicate | TokenQuery, IntPtr.Zero,
            SecurityImpersonation, TokenPrimary, out var primary))
            throw LastError("DuplicateTokenEx (linked limited token)");
        using var launchToken = primary;
        if (!CreateProcessAsUserW(launchToken, executable, command, IntPtr.Zero, IntPtr.Zero, true,
            flags | CreateSuspended, environment, directory, ref startup, out var child))
            throw LastError("CreateProcessAsUserW (linked limited token on private desktop)");

        try
        {
            // Check the actual process token before allowing Altove to execute any code.
            using var childToken = QueryProcessToken(child.Process);
            RequireLimitedToken(childToken, callerSid);
            uint suspended = ResumeThread(child.Thread);
            if (suspended == uint.MaxValue)
                throw LastError("ResumeThread (directory control)");
            if (suspended != 1)
                throw new InvalidOperationException("Unexpected primary thread suspend count for the directory control.");
            return child;
        }
        catch
        {
            using var childProcess = new SafeFileHandle(child.Process, true);
            using var childThread = new SafeFileHandle(child.Thread, true);
            TerminateProcess(childProcess, 1);
            throw;
        }
    }

    private static SafeAccessTokenHandle QueryProcessToken(IntPtr process)
    {
        if (!OpenProcessToken(process, TokenQuery, out var token))
            throw LastError("OpenProcessToken");
        return token;
    }

    private static void RequireLimitedToken(SafeAccessTokenHandle token, SecurityIdentifier expectedSid)
    {
        if (ReadTokenFlag(token, TokenElevationType) != TokenElevationTypeLimited
            || ReadTokenFlag(token, TokenElevation) != 0)
            throw new InvalidOperationException("The directory control must run with a limited token.");
        using var identity = new WindowsIdentity(token.DangerousGetHandle());
        if (expectedSid == null || !expectedSid.Equals(identity.User))
            throw new InvalidOperationException("The directory control token does not belong to the benchmark user.");
    }

    private static int ReadTokenFlag(SafeAccessTokenHandle token, int information)
    {
        if (!GetTokenInformation(token, information, out int value, sizeof(int), out _))
            throw LastError($"GetTokenInformation (class {information})");
        return value;
    }

    private static void SetAttribute(IntPtr attributes, int name, GCHandle values, int count)
    {
        if (!UpdateProcThreadAttribute(attributes, 0, (UIntPtr)name, values.AddrOfPinnedObject(),
            (UIntPtr)(count * IntPtr.Size), IntPtr.Zero, IntPtr.Zero))
            throw LastError($"UpdateProcThreadAttribute (0x{name:x})");
    }

    private static SafeFileHandle OpenHandle(string path, uint access, uint creation)
    {
        string nativePath = path;
        if (path.Length >= 260 && Path.IsPathFullyQualified(path) && !path.StartsWith(@"\\?\", StringComparison.Ordinal))
        {
            string full = Path.GetFullPath(path);
            nativePath = full.StartsWith(@"\\", StringComparison.Ordinal) ? @"\\?\UNC\" + full[2..] : @"\\?\" + full;
        }
        var security = new SecurityAttributes { Size = Marshal.SizeOf<SecurityAttributes>(), Inherit = true };
        var handle = CreateFileW(nativePath, access, 0x00000007, ref security, creation, 0x00000080, IntPtr.Zero);
        if (handle.IsInvalid)
        {
            var error = LastError($"CreateFileW ({path})");
            handle.Dispose();
            throw error;
        }
        return handle;
    }

    private static string QuotePath(string path)
    {
        int trailing = path.Length - path.TrimEnd('\\').Length;
        return "\"" + path + new string('\\', trailing) + "\"";
    }

    private void RequireOwnedWindow(IntPtr window)
    {
        if (!Windows().Contains(window))
            throw new ArgumentException("Expected the Altove test process window on its private desktop", nameof(window));
    }

    private void RequireClientPoint(IntPtr window, int x, int y)
    {
        var client = Client(window);
        if (x < 0 || y < 0 || x >= client.Width || y >= client.Height)
            throw new ArgumentOutOfRangeException(nameof(x), $"Point ({x}, {y}) is outside the test window");
    }

    private bool InJob(uint pid)
    {
        using var candidate = OpenProcess(0x1000, false, pid); // PROCESS_QUERY_LIMITED_INFORMATION
        return !candidate.IsInvalid && IsProcessInJob(candidate, job, out bool result) && result;
    }

    private void ThrowIfDisposed()
    {
        if (disposed)
            throw new ObjectDisposedException(nameof(PrivateDesktop));
    }

    private int ExitCode()
    {
        if (!GetExitCodeProcess(process, out uint code))
            throw LastError("GetExitCodeProcess");
        return unchecked((int)code);
    }

    private static string ObjectName(IntPtr handle)
    {
        var name = new StringBuilder(256);
        if (!GetUserObjectInformationW(handle, UserObjectName, name, (uint)name.Capacity * sizeof(char), out _))
            throw LastError("GetUserObjectInformationW");
        return name.ToString();
    }

    private static bool HasClass(IntPtr window, string windowClass)
    {
        var name = new StringBuilder(64);
        return GetClassNameW(window, name, name.Capacity) > 0 && name.ToString() == windowClass;
    }

    private static int PackedPoint(int x, int y) => (x & 0xffff) | ((y & 0xffff) << 16);

    private static int PackedScreenPoint(IntPtr window, int x, int y) =>
        WithPhysicalCoordinates(() =>
        {
            var point = new Point { X = x, Y = y };
            if (!ClientToScreen(window, ref point))
                throw LastError("ClientToScreen");
            return PackedPoint(point.X, point.Y);
        });

    private static T WithPhysicalCoordinates<T>(Func<T> action)
    {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4)); // PER_MONITOR_AWARE_V2
        if (previous == IntPtr.Zero)
            throw LastError("SetThreadDpiAwarenessContext");
        try { return action(); }
        finally { SetThreadDpiAwarenessContext(previous); }
    }

    private static void Post(IntPtr window, uint message, uint parameter, int argument)
    {
        if (!PostMessageW(window, message, (UIntPtr)parameter, new IntPtr(argument)))
            throw LastError($"PostMessageW (0x{message:x})");
    }

    private static int Send(IntPtr window, uint message, int argument, uint parameter = 0)
    {
        const uint AbortIfHung = 0x0002;
        if (SendMessageTimeoutW(window, message, (UIntPtr)parameter, new IntPtr(argument),
            AbortIfHung, 1000, out var result) == IntPtr.Zero)
            throw LastError($"SendMessageTimeoutW (0x{message:x})");
        return unchecked((int)result.ToInt64());
    }

    private static Win32Exception LastError(string operation) => new(Marshal.GetLastWin32Error(), operation);

    [StructLayout(LayoutKind.Sequential)]
    private struct Point { internal int X, Y; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { internal int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    private struct GuiThreadInfo
    {
        internal uint Size, Flags;
        internal IntPtr Active, Focus, Capture, Menu, Move, Caret;
        internal Rect CaretBounds;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct MonitorInfo { internal int Size; internal Rect Monitor, Work; internal uint Flags; }
    [StructLayout(LayoutKind.Sequential)]
    private struct SecurityAttributes
    {
        internal int Size;
        internal IntPtr Descriptor;
        [MarshalAs(UnmanagedType.Bool)] internal bool Inherit;
    }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct StartupInfo
    {
        internal int Size;
        internal string Reserved, Desktop, Title;
        internal uint X, Y, Width, Height, ColumnCount, RowCount, Fill, Flags;
        internal ushort Show, ReservedSize;
        internal IntPtr ReservedData, Input, Output, Error;
    }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct StartupInfoEx { internal StartupInfo Info; internal IntPtr Attributes; }
    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessInfo
    {
        internal IntPtr Process, Thread;
        internal uint ProcessId, ThreadId;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct BasicJobLimits
    {
        internal long ProcessTime, JobTime;
        internal uint Flags;
        internal UIntPtr MinimumWorkingSet, MaximumWorkingSet;
        internal uint ActiveProcessLimit;
        internal UIntPtr Affinity;
        internal uint PriorityClass, SchedulingClass;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct IoCounters
    {
        internal ulong ReadOperations, WriteOperations, OtherOperations, ReadBytes, WriteBytes, OtherBytes;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct JobLimits
    {
        internal BasicJobLimits Basic;
        internal IoCounters Io;
        internal UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
    }

    private delegate bool EnumWindow(IntPtr window, IntPtr parameter);

    [StructLayout(LayoutKind.Sequential)]
    private struct PropertyKey { internal Guid Format; internal uint Id; }

    [StructLayout(LayoutKind.Explicit, Size = 24)] // PROPVARIANT on Windows x64.
    private struct PropertyValue
    {
        [FieldOffset(0)] internal ushort Type;
        [FieldOffset(8)] internal IntPtr String;
    }

    [ComImport, Guid("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IPropertyStore
    {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int GetAt(uint index, out PropertyKey key);
        [PreserveSig] int GetValue(in PropertyKey key, out PropertyValue value);
    }

    [DllImport("shell32.dll", ExactSpelling = true)]
    private static extern int SHGetPropertyStoreForWindow(IntPtr window, in Guid iid,
        [MarshalAs(UnmanagedType.Interface)] out IPropertyStore store);
    [DllImport("shlwapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern int SHLoadIndirectString(string source, StringBuilder output, uint length, IntPtr reserved);
    [DllImport("ole32.dll", ExactSpelling = true)]
    private static extern int PropVariantClear(ref PropertyValue value);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateDesktopW(string name, IntPtr device, IntPtr mode, uint flags, uint access, IntPtr security);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetThreadDesktop(IntPtr desktop);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool AttachThreadInput(uint source, uint target, bool attach);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetKeyboardState([Out] byte[] state);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetKeyboardState(byte[] state);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
    [DllImport("user32.dll")]
    private static extern IntPtr GetProcessWindowStation();
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool GetUserObjectInformationW(IntPtr handle, uint index, StringBuilder output, uint bytes, out uint required);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool EnumDesktopWindows(IntPtr desktop, EnumWindow callback, IntPtr parameter);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetGUIThreadInfo(uint thread, ref GuiThreadInfo info);
    [DllImport("user32.dll")]
    private static extern IntPtr GetWindow(IntPtr window, uint command);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowTextW(IntPtr window, StringBuilder title, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassNameW(IntPtr window, StringBuilder className, int max);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")]
    private static extern bool IsZoomed(IntPtr window);
    [DllImport("user32.dll")]
    private static extern bool IsIconic(IntPtr window);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowPos(IntPtr window, IntPtr insertAfter, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool ScreenToClient(IntPtr window, ref Point point);
    [DllImport("user32.dll")]
    private static extern IntPtr MonitorFromPoint(Point point, uint flags);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetMonitorInfoW(IntPtr monitor, ref MonitorInfo info);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool PostMessageW(IntPtr window, uint message, UIntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr SendMessageTimeoutW(IntPtr window, uint message, UIntPtr wparam,
        IntPtr lparam, uint flags, uint timeout, out IntPtr result);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateJobObjectW(IntPtr security, string name);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetInformationJobObject(SafeFileHandle job, int infoClass, ref JobLimits limits, uint bytes);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern SafeFileHandle OpenProcess(uint access, bool inherit, uint processId);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool IsProcessInJob(SafeFileHandle process, SafeFileHandle job, [MarshalAs(UnmanagedType.Bool)] out bool result);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool InitializeProcThreadAttributeList(IntPtr attributes, int count, uint flags, ref IntPtr bytes);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool UpdateProcThreadAttribute(IntPtr attributes, uint flags, UIntPtr name, IntPtr values, UIntPtr size, IntPtr oldValue, IntPtr oldSize);
    [DllImport("kernel32.dll")]
    private static extern void DeleteProcThreadAttributeList(IntPtr attributes);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CreateProcessW(string program, StringBuilder command, IntPtr processSecurity, IntPtr threadSecurity,
        bool inherit, uint flags, IntPtr environment, string directory, ref StartupInfoEx startup, out ProcessInfo process);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern bool CreateProcessAsUserW(SafeAccessTokenHandle token, string program, StringBuilder command,
        IntPtr processSecurity, IntPtr threadSecurity, bool inherit, uint flags, IntPtr environment, string directory,
        ref StartupInfoEx startup, out ProcessInfo process);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint rights, out SafeAccessTokenHandle token);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(SafeAccessTokenHandle token, int information, out IntPtr value, int bytes, out int required);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(SafeAccessTokenHandle token, int information, out int value, int bytes, out int required);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool DuplicateTokenEx(SafeAccessTokenHandle token, uint rights, IntPtr security,
        int impersonation, int type, out SafeAccessTokenHandle duplicate);
    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool TerminateProcess(SafeFileHandle process, uint exitCode);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(string path, uint access, uint share, ref SecurityAttributes security, uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint WaitForSingleObject(SafeFileHandle process, uint timeout);
    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetExitCodeProcess(SafeFileHandle process, out uint code);
}
