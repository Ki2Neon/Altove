#nullable enable

using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;
using System.Threading;

namespace Altove.UiTests;

// A native window in the test worker process, on Altove's private desktop.
public sealed class NativeDropTarget : IDisposable
{
    private const uint Copy = 1;
    private const int FileDrop = 15;
    private const uint Quit = 0x0012;
    private readonly ManualResetEventSlim ready = new(false);
    private readonly Thread thread;
    private readonly Receiver receiver = new();
    private uint threadId;
    private Exception? startFailure;

    public IntPtr Window { get; private set; }
    public int EnterCount => Volatile.Read(ref receiver.Entries);
    public int DropCount => Volatile.Read(ref receiver.Drops);
    public string[]? Paths => Volatile.Read(ref receiver.Paths);
    public string? DropError => Volatile.Read(ref receiver.Error);

    public NativeDropTarget(IntPtr desktop, WindowBounds bounds)
    {
        thread = new Thread(() => Run(desktop, bounds)) { IsBackground = true };
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        if (!ready.Wait(5000)) throw new TimeoutException("The native OLE target did not initialize.");
        if (startFailure != null) throw new InvalidOperationException("The native OLE target failed.", startFailure);
    }

    private void Run(IntPtr desktop, WindowBounds bounds)
    {
        bool initialized = false;
        bool registered = false;
        try
        {
            if (!SetThreadDesktop(desktop) || SetThreadDpiAwarenessContext(new IntPtr(-4)) == IntPtr.Zero)
                throw new Win32Exception();
            Marshal.ThrowExceptionForHR(OleInitialize(IntPtr.Zero));
            initialized = true;
            Window = CreateWindowExW(0x08000080, "STATIC", "Altove OLE test target", 0x90000000,
                bounds.X, bounds.Y, bounds.Width, bounds.Height,
                IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
            if (Window == IntPtr.Zero) throw new Win32Exception();
            Marshal.ThrowExceptionForHR(RegisterDragDrop(Window, receiver));
            registered = true;
            threadId = GetCurrentThreadId();
            ready.Set();
            while (GetMessageW(out var message, IntPtr.Zero, 0, 0) > 0)
                DispatchMessageW(ref message);
        }
        catch (Exception error)
        {
            startFailure = error;
        }
        finally
        {
            if (registered) RevokeDragDrop(Window);
            if (Window != IntPtr.Zero) DestroyWindow(Window);
            if (initialized) OleUninitialize();
            ready.Set();
        }
    }

    public void Dispose()
    {
        if (thread.IsAlive)
        {
            PostThreadMessageW(threadId, Quit, IntPtr.Zero, IntPtr.Zero);
            if (!thread.Join(5000)) throw new TimeoutException("The native OLE target did not exit.");
        }
        ready.Dispose();
    }

    [ComVisible(true)]
    [Guid("00000122-0000-0000-C000-000000000046")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface INativeDropTarget
    {
        [PreserveSig] int DragEnter(IDataObject data, uint keys, Point point, ref uint effect);
        [PreserveSig] int DragOver(uint keys, Point point, ref uint effect);
        [PreserveSig] int DragLeave();
        [PreserveSig] int Drop(IDataObject data, uint keys, Point point, ref uint effect);
    }

    [ComVisible(true)]
    [ClassInterface(ClassInterfaceType.None)]
    public sealed class Receiver : INativeDropTarget
    {
        internal int Entries;
        internal int Drops;
        internal string[]? Paths;
        internal string? Error;
        private bool canCopy;

        private static FORMATETC FileDropFormat() => new()
        {
            cfFormat = FileDrop,
            dwAspect = DVASPECT.DVASPECT_CONTENT,
            lindex = -1,
            tymed = TYMED.TYMED_HGLOBAL,
        };

        public int DragEnter(IDataObject data, uint keys, Point point, ref uint effect)
        {
            var format = FileDropFormat();
            canCopy = (effect & Copy) != 0 && data.QueryGetData(ref format) == 0;
            effect = canCopy ? Copy : 0;
            Interlocked.Increment(ref Entries);
            return 0;
        }

        public int DragOver(uint keys, Point point, ref uint effect)
        {
            effect &= canCopy ? Copy : 0;
            return 0;
        }

        public int DragLeave()
        {
            canCopy = false;
            return 0;
        }

        public int Drop(IDataObject data, uint keys, Point point, ref uint effect)
        {
            try
            {
                var format = FileDropFormat();
                data.GetData(ref format, out var medium);
                try
                {
                    if (medium.tymed != TYMED.TYMED_HGLOBAL || medium.unionmember == IntPtr.Zero)
                        throw new InvalidOperationException("CF_HDROP did not contain an HGLOBAL.");
                    uint count = DragQueryFileW(medium.unionmember, uint.MaxValue, null, 0);
                    var paths = new string[count];
                    for (uint index = 0; index < count; index++)
                    {
                        uint length = DragQueryFileW(medium.unionmember, index, null, 0);
                        var path = new StringBuilder(checked((int)length + 1));
                        if (length == 0 || DragQueryFileW(medium.unionmember, index, path, (uint)path.Capacity) != length)
                            throw new InvalidOperationException("Could not read one of the dropped paths.");
                        paths[index] = path.ToString();
                    }
                    Volatile.Write(ref Paths, paths);
                }
                finally { ReleaseStgMedium(ref medium); }
                effect &= Copy;
            }
            catch (Exception error)
            {
                Volatile.Write(ref Error, error.Message);
                effect = 0;
            }
            finally { Interlocked.Increment(ref Drops); }
            return 0;
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Point { internal int X, Y; }

    [StructLayout(LayoutKind.Sequential)]
    private struct Message
    {
        internal IntPtr Window;
        internal uint Id;
        internal IntPtr Word, Long;
        internal uint Time;
        internal Point Point;
        internal uint Private;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetThreadDesktop(IntPtr desktop);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern IntPtr CreateWindowExW(uint exStyle, string windowClass, string title,
        uint style, int x, int y, int width, int height, IntPtr parent, IntPtr menu, IntPtr module, IntPtr data);
    [DllImport("user32.dll")]
    private static extern bool DestroyWindow(IntPtr window);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern int GetMessageW(out Message message, IntPtr window, uint start, uint end);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern IntPtr DispatchMessageW(ref Message message);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern bool PostThreadMessageW(uint thread, uint message, IntPtr word, IntPtr data);
    [DllImport("ole32.dll")]
    private static extern int OleInitialize(IntPtr reserved);
    [DllImport("ole32.dll")]
    private static extern void OleUninitialize();
    [DllImport("ole32.dll")]
    private static extern int RegisterDragDrop(IntPtr window, [MarshalAs(UnmanagedType.Interface)] INativeDropTarget target);
    [DllImport("ole32.dll")]
    private static extern int RevokeDragDrop(IntPtr window);
    [DllImport("ole32.dll")]
    private static extern void ReleaseStgMedium(ref STGMEDIUM medium);
    [DllImport("shell32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern uint DragQueryFileW(IntPtr drop, uint index, StringBuilder? path, uint capacity);
}
