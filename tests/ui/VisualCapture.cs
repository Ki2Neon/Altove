using System;
using System.Buffers.Binary;
using System.ComponentModel;
using System.IO;
using System.IO.Compression;
using System.Runtime.InteropServices;

namespace Altove.UiTests;

public static class VisualCapture
{
    // Capture the client composition, including GPUI's DirectComposition surface.
    private const uint ClientAndFullContent = 0x00000003;
    private static readonly IntPtr PerMonitorV2 = new(-4);

    public static VisualFrame Capture(IntPtr window)
    {
        IntPtr previousDpi = SetThreadDpiAwarenessContext(PerMonitorV2);
        if (previousDpi == IntPtr.Zero)
            throw Win32Error(nameof(SetThreadDpiAwarenessContext));

        try
        {
            if (!GetClientRect(window, out Rect client))
                throw Win32Error(nameof(GetClientRect));
            if (client.Right <= 0 || client.Bottom <= 0)
                throw new InvalidOperationException("The test window does not have a drawable client area.");

            return CaptureClient(window, client.Right, client.Bottom);
        }
        finally
        {
            SetThreadDpiAwarenessContext(previousDpi);
        }
    }

    private static VisualFrame CaptureClient(IntPtr window, int width, int height)
    {
        var frame = CaptureBitmap(width, height, dc =>
        {
            if (!PrintWindow(window, dc, ClientAndFullContent))
                throw Win32Error(nameof(PrintWindow));
        });
        if (frame.CountColor(0, 0, width, height, frame.Pixel(0, 0)) == width * height)
            throw new InvalidOperationException("PrintWindow returned a uniform image; the composed window is unavailable.");
        return frame;
    }

    public static VisualFrame CaptureExecutableIcon(string executable)
    {
        if (ExtractIconExW(executable, 0, out IntPtr icon, IntPtr.Zero, 1) != 1 || icon == IntPtr.Zero)
            throw new InvalidOperationException("The executable contains no application icon.");
        try { return CaptureIcon(icon, 32); }
        finally { DestroyIcon(icon); }
    }

    public static VisualFrame CaptureIcon(IntPtr icon, int side) =>
        CaptureBitmap(side, side, dc =>
        {
            if (!DrawIconEx(dc, 0, 0, icon, side, side, 0, IntPtr.Zero, 3))
                throw Win32Error(nameof(DrawIconEx));
        });

    private static VisualFrame CaptureBitmap(int width, int height, Action<IntPtr> draw)
    {
        byte[] pixels = new byte[checked(width * height * 4)];
        var header = new DibHeader
        {
            Size = Marshal.SizeOf<DibHeader>(),
            Width = width,
            Height = -height,
            Planes = 1,
            BitsPerPixel = 32
        };
        IntPtr dc = CreateCompatibleDC(IntPtr.Zero);
        if (dc == IntPtr.Zero)
            throw Win32Error(nameof(CreateCompatibleDC));

        IntPtr bitmap = IntPtr.Zero;
        IntPtr previous = IntPtr.Zero;
        try
        {
            bitmap = CreateDIBSection(dc, ref header, 0, out IntPtr data, IntPtr.Zero, 0);
            if (bitmap == IntPtr.Zero || data == IntPtr.Zero)
                throw Win32Error(nameof(CreateDIBSection));
            IntPtr selected = SelectObject(dc, bitmap);
            if (selected == IntPtr.Zero || selected == new IntPtr(-1))
                throw Win32Error(nameof(SelectObject));
            previous = selected;

            draw(dc);
            GdiFlush();
            Marshal.Copy(data, pixels, 0, pixels.Length);
            return new VisualFrame(width, height, pixels);
        }
        finally
        {
            if (previous != IntPtr.Zero)
                SelectObject(dc, previous);
            if (bitmap != IntPtr.Zero)
                DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }

    private static Win32Exception Win32Error(string operation) =>
        new(Marshal.GetLastWin32Error(), operation);

    [StructLayout(LayoutKind.Sequential)]
    private struct Rect
    {
        public int Left, Top, Right, Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct DibHeader
    {
        public int Size, Width, Height;
        public ushort Planes, BitsPerPixel;
        public int Compression, ImageSize, HorizPixelsPerMeter, VertPixelsPerMeter,
            ColorsUsed, ImportantColors;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool PrintWindow(IntPtr window, IntPtr dc, uint flags);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DrawIconEx(IntPtr dc, int x, int y, IntPtr icon, int width, int height,
        uint step, IntPtr background, uint flags);
    [DllImport("user32.dll")]
    private static extern bool DestroyIcon(IntPtr icon);
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern uint ExtractIconExW(string file, int index, out IntPtr large, IntPtr small, uint count);
    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateCompatibleDC(IntPtr dc);
    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateDIBSection(IntPtr dc, ref DibHeader header, uint usage,
        out IntPtr data, IntPtr section, uint offset);
    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr SelectObject(IntPtr dc, IntPtr value);
    [DllImport("gdi32.dll")]
    private static extern bool GdiFlush();
    [DllImport("gdi32.dll")]
    private static extern bool DeleteObject(IntPtr value);
    [DllImport("gdi32.dll")]
    private static extern bool DeleteDC(IntPtr dc);
}

public sealed class VisualFrame
{
    private readonly byte[] pixels;
    public int Width { get; }
    public int Height { get; }

    internal VisualFrame(int width, int height, byte[] pixels)
    {
        Width = width;
        Height = height;
        this.pixels = pixels;
    }

    public int Pixel(int x, int y)
    {
        ValidateRegion(x, y, 1, 1);
        return RgbAt((y * Width + x) * 4);
    }

    public int CountColor(int x, int y, int width, int height, int rgb, int tolerance = 0)
    {
        ValidateRegion(x, y, width, height);
        ValidateTolerance(tolerance);
        int count = 0;
        for (int row = y; row < y + height; row++)
        {
            int position = (row * Width + x) * 4;
            for (int column = 0; column < width; column++, position += 4)
                if (ColorsMatch(RgbAt(position), rgb, tolerance))
                    count++;
        }
        return count;
    }

    public int CountDifferent(VisualFrame other, int x, int y, int width, int height, int tolerance = 0)
    {
        ValidateRegion(x, y, width, height);
        other.ValidateRegion(x, y, width, height);
        ValidateTolerance(tolerance);
        int count = 0;
        for (int row = y; row < y + height; row++)
        {
            int position = (row * Width + x) * 4;
            int otherPosition = (row * other.Width + x) * 4;
            for (int column = 0; column < width; column++, position += 4, otherPosition += 4)
                if (!ColorsMatch(RgbAt(position), other.RgbAt(otherPosition), tolerance))
                    count++;
        }
        return count;
    }

    private int RgbAt(int position) =>
        (pixels[position + 2] << 16) | (pixels[position + 1] << 8) | pixels[position];

    private void ValidateRegion(int x, int y, int width, int height)
    {
        if (x < 0 || y < 0 || width < 0 || height < 0 || x > Width - width || y > Height - height)
            throw new ArgumentOutOfRangeException(nameof(x),
                $"Region ({x}, {y}, {width}, {height}) lies outside the {Width}x{Height} client image.");
    }

    private static void ValidateTolerance(int tolerance)
    {
        if ((uint)tolerance > 255)
            throw new ArgumentOutOfRangeException(nameof(tolerance));
    }

    private static bool ColorsMatch(int first, int second, int tolerance) =>
        Math.Abs(((first >> 16) & 255) - ((second >> 16) & 255)) <= tolerance &&
        Math.Abs(((first >> 8) & 255) - ((second >> 8) & 255)) <= tolerance &&
        Math.Abs((first & 255) - (second & 255)) <= tolerance;

    public void Save(string path)
    {
        using var payload = new MemoryStream();
        using (var compressed = new ZLibStream(payload, CompressionLevel.Fastest, leaveOpen: true))
        {
            var row = new byte[Width * 3 + 1];
            for (int y = 0; y < Height; y++)
            {
                for (int x = 0; x < Width; x++)
                {
                    int source = (y * Width + x) * 4;
                    int target = 1 + x * 3;
                    row[target] = pixels[source + 2];
                    row[target + 1] = pixels[source + 1];
                    row[target + 2] = pixels[source];
                }
                compressed.Write(row);
            }
        }

        using var output = File.Create(path);
        output.Write(new byte[] { 137, 80, 78, 71, 13, 10, 26, 10 });
        Span<byte> header = stackalloc byte[13];
        header.Clear();
        BinaryPrimitives.WriteInt32BigEndian(header, Width);
        BinaryPrimitives.WriteInt32BigEndian(header.Slice(4), Height);
        header[8] = 8;
        header[9] = 2;
        WriteChunk(output, "IHDR"u8, header);
        WriteChunk(output, "IDAT"u8, payload.GetBuffer().AsSpan(0, checked((int)payload.Length)));
        WriteChunk(output, "IEND"u8, ReadOnlySpan<byte>.Empty);
    }

    private static readonly uint[] CrcTable = BuildCrcTable();

    private static uint[] BuildCrcTable()
    {
        var table = new uint[256];
        for (uint value = 0; value < table.Length; value++)
        {
            uint crc = value;
            for (int bit = 0; bit < 8; bit++)
                crc = (crc & 1) == 1 ? (crc >> 1) ^ 0xedb88320 : crc >> 1;
            table[value] = crc;
        }
        return table;
    }

    private static void WriteChunk(Stream output, ReadOnlySpan<byte> type, ReadOnlySpan<byte> data)
    {
        Span<byte> number = stackalloc byte[4];
        BinaryPrimitives.WriteInt32BigEndian(number, data.Length);
        output.Write(number);
        output.Write(type);
        output.Write(data);

        uint crc = uint.MaxValue;
        foreach (byte value in type)
            crc = CrcTable[(crc ^ value) & 255] ^ (crc >> 8);
        foreach (byte value in data)
            crc = CrcTable[(crc ^ value) & 255] ^ (crc >> 8);
        BinaryPrimitives.WriteUInt32BigEndian(number, ~crc);
        output.Write(number);
    }
}
