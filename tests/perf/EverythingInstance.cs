using System;
using System.Buffers.Binary;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading.Tasks;

public sealed class EverythingSample
{
    public double IpcMs { get; set; }
    public double FinishedMs { get; set; }
    public uint Total { get; set; }
    public string[] Paths { get; set; }
}

// Query2 structures and message IDs are from the public Everything SDK's ipc/everything_ipc.h.
public sealed class EverythingInstance : IDisposable
{
    private const uint WmCopyData = 0x004A;
    private const uint WmUser = 0x0400;
    private const uint IsDbLoaded = 401;
    private const int Query2W = 18;
    private const int FullPathAndName = 4;
    private const int NameAscending = 1;
    private const int ListHeaderSize = 20;
    private const int ItemHeaderSize = 8;
    private const int GwlpWndProc = -4;
    private const uint SmtoAbortIfHung = 0x0002;
    private const uint QsAllInput = 0x04FF;
    private const uint MwmoInputAvailable = 0x0004;
    private const uint PmRemove = 0x0001;
    private static readonly IntPtr HwndMessage = new IntPtr(-3);

    [StructLayout(LayoutKind.Sequential)]
    private struct CopyData
    {
        public IntPtr Id;
        public int Length;
        public IntPtr Data;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Message
    {
        public IntPtr Window;
        public uint Id;
        public IntPtr Word;
        public IntPtr Long;
        public uint Time;
        public int X;
        public int Y;
        public uint Private;
    }

    private delegate IntPtr WindowProc(IntPtr window, uint message, IntPtr word, IntPtr data);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr FindWindow(string windowClass, string title);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateWindowEx(uint exStyle, string windowClass, string title, uint style,
        int x, int y, int width, int height, IntPtr parent, IntPtr menu, IntPtr module, IntPtr data);

    [DllImport("user32.dll", EntryPoint = "SetWindowLongPtrW", SetLastError = true)]
    private static extern IntPtr SetWindowProc(IntPtr window, int index, WindowProc proc);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr CallWindowProc(IntPtr proc, IntPtr window, uint message, IntPtr word, IntPtr data);

    [DllImport("user32.dll")]
    private static extern bool DestroyWindow(IntPtr window);

    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW")]
    private static extern IntPtr SendCopyData(IntPtr window, uint message, IntPtr word, ref CopyData data,
        uint flags, uint timeout, out IntPtr result);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeout(IntPtr window, uint message, IntPtr word, IntPtr data,
        uint flags, uint timeout, out IntPtr result);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern bool PeekMessage(out Message message, IntPtr window, uint first, uint last, uint remove);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr DispatchMessage(ref Message message);

    [DllImport("user32.dll")]
    private static extern uint MsgWaitForMultipleObjectsEx(uint count, IntPtr handles, uint timeout, uint mask, uint flags);

    private readonly WindowProc receive;
    private readonly IntPtr original;
    private readonly string windowClass;
    private IntPtr replyWindow;
    private IntPtr server;
    private int requestId;
    private byte[] reply;

    public EverythingInstance(string name)
    {
        windowClass = string.IsNullOrEmpty(name) ? "EVERYTHING_TASKBAR_NOTIFICATION" :
            "EVERYTHING_TASKBAR_NOTIFICATION_(" + name + ")";
        receive = Receive;
        // A message-only STATIC window never displays or enters the taskbar.
        replyWindow = CreateWindowEx(0, "STATIC", null, 0, 0, 0, 0, 0,
            HwndMessage, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (replyWindow == IntPtr.Zero) throw new System.ComponentModel.Win32Exception();
        original = SetWindowProc(replyWindow, GwlpWndProc, receive);
        if (original == IntPtr.Zero)
        {
            DestroyWindow(replyWindow);
            throw new System.ComponentModel.Win32Exception();
        }
    }

    public bool IsReady()
    {
        server = FindWindow(windowClass, null);
        return server != IntPtr.Zero &&
            SendMessageTimeout(server, WmUser, new IntPtr(IsDbLoaded), IntPtr.Zero, SmtoAbortIfHung, 250, out var ready) != IntPtr.Zero &&
            ready != IntPtr.Zero;
    }

    private IntPtr Receive(IntPtr window, uint message, IntPtr word, IntPtr data)
    {
        if (message == WmCopyData)
        {
            var copy = Marshal.PtrToStructure<CopyData>(data);
            if (copy.Id == new IntPtr(requestId) && copy.Length >= ListHeaderSize && copy.Length <= 8 * 1024 * 1024)
            {
                reply = new byte[copy.Length];
                Marshal.Copy(copy.Data, reply, 0, copy.Length);
                return new IntPtr(1);
            }
        }
        return CallWindowProc(original, window, message, word, data);
    }

    public EverythingSample Search(string text, uint max, bool materialize)
    {
        var started = Stopwatch.GetTimestamp();
        reply = null;
        var header = new int[] { unchecked((int)replyWindow.ToInt64()), ++requestId, 0, 0, (int)max, FullPathAndName, NameAscending };
        var textBytes = Encoding.Unicode.GetBytes(text + '\0');
        var headerBytes = header.Length * sizeof(int);
        var query = Marshal.AllocHGlobal(headerBytes + textBytes.Length);
        try
        {
            Marshal.Copy(header, 0, query, header.Length);
            Marshal.Copy(textBytes, 0, IntPtr.Add(query, headerBytes), textBytes.Length);
            var copy = new CopyData { Id = new IntPtr(Query2W), Length = headerBytes + textBytes.Length, Data = query };
            if (SendCopyData(server, WmCopyData, replyWindow, ref copy, SmtoAbortIfHung, 5000, out var accepted) == IntPtr.Zero || accepted == IntPtr.Zero)
                throw new InvalidOperationException("Everything rejected the benchmark Query2 request.");
        }
        finally
        {
            Marshal.FreeHGlobal(query);
        }
        while (reply == null)
        {
            var remaining = 5000 - (int)Stopwatch.GetElapsedTime(started).TotalMilliseconds;
            if (remaining <= 0) throw new TimeoutException("Everything did not return benchmark results.");
            // Win32 dispatches synchronous WM_COPYDATA during PeekMessage.
            MsgWaitForMultipleObjectsEx(0, IntPtr.Zero, (uint)remaining, QsAllInput, MwmoInputAvailable);
            while (PeekMessage(out var message, replyWindow, 0, 0, PmRemove)) DispatchMessage(ref message);
        }
        var ipcMs = Stopwatch.GetElapsedTime(started).TotalMilliseconds;
        var total = ReadUInt(0);
        var count = ReadUInt(sizeof(int));
        if (count > max || count > (reply.Length - ListHeaderSize) / ItemHeaderSize)
            throw new InvalidOperationException("Invalid Everything result count.");
        var paths = materialize ? new string[count] : Array.Empty<string>();
        for (var i = 0; i < paths.Length; i++)
        {
            var offset = checked((int)ReadUInt(ListHeaderSize + i * ItemHeaderSize + sizeof(int)));
            var bytes = checked((int)(ReadUInt(offset) * sizeof(char)));
            paths[i] = Encoding.Unicode.GetString(reply.AsSpan(offset + sizeof(int), bytes));
        }
        return new EverythingSample
        {
            IpcMs = ipcMs,
            FinishedMs = Stopwatch.GetElapsedTime(started).TotalMilliseconds,
            Total = total,
            Paths = paths,
        };
    }

    private uint ReadUInt(int offset) => BinaryPrimitives.ReadUInt32LittleEndian(reply.AsSpan(offset));

    public void Dispose()
    {
        if (replyWindow != IntPtr.Zero)
        {
            DestroyWindow(replyWindow);
            replyWindow = IntPtr.Zero;
            GC.KeepAlive(receive);
        }
    }

    public static string RelativePath(int row)
    {
        var folder = row < 10 ? "jqtwr-box" : $"batch-{row / 500:D4}";
        var name = row == 0 ? "data-zvpkx.txt" :
            row == 1 ? "data-設計Doc文書.txt" :
            row >= 10 && row < 110 ? $"data-vzyqm-{row:D7}.txt" : $"data-{row:D7}.txt";
        return Path.Combine(folder, name);
    }

    public static void CreateCorpus(string root, int rows)
    {
        Parallel.For(0, (rows + 499) / 500, new ParallelOptions { MaxDegreeOfParallelism = 4 }, batch =>
        {
            for (var index = batch * 500; index < Math.Min(rows, (batch + 1) * 500); index++)
            {
                var path = Path.Combine(root, RelativePath(index));
                Directory.CreateDirectory(Path.GetDirectoryName(path));
                using (File.Create(path)) { }
            }
        });
    }
}
