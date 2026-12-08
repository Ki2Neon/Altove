#nullable enable

using System;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading;

namespace Altove.UiTests;

public static partial class Scenarios
{
    private static readonly Regex SearchFrame = new(
        @"(?m)^altove_perf search_(first|final)_frame ([0-9.]+) ([0-9]+)\r?$");

    private sealed record FrameMarker(double ScheduledMs, double ObservedMs, int Count);

    private static void CDriveSearchRender(string executable, string artifacts, string? profile, int diskIndexGiB)
    {
        const int memoryMiB = 32_768;
        string settings = DraculaSettings[..^1]
            + $",\"search_index_memory_mib\":{memoryMiB},\"search_index_disk_gib\":{diskIndexGiB}}}";
        using var desktop = new PrivateDesktop(executable, @"C:\", artifacts, settings,
            isolatedProfile: string.IsNullOrEmpty(profile) ? null : profile, searchBenchmark: true);
        IntPtr window = desktop.WaitForWindow();
        WaitForWatchedListing(desktop);
        var client = desktop.Client(window);
        var scale = new Scale(client.Dpi);
        if (client.Height < scale.Pixels(540))
            throw new InvalidOperationException("The C: search benchmark needs room to render all ten result rows.");

        int ButtonCenter(int right) => client.Width - scale.Pixels(right);
        bool Enabled(VisualFrame frame, int right)
        {
            var area = new Region(ButtonCenter(right) - scale.Pixels(10), scale.Pixels(62),
                scale.Pixels(20), scale.Pixels(16));
            return area.Count(frame, DraculaSelected, 8) > area.Area / 2;
        }
        desktop.Click(window, ButtonCenter(56), scale.Pixels(70)); // Regex
        desktop.Click(window, ButtonCenter(19), scale.Pixels(70)); // Nested search
        WaitForState(() => CaptureSearchWindow(window) is { } frame && Enabled(frame, 56) && Enabled(frame, 19),
            "The private desktop did not enable regex and nested C: search.");
        desktop.MovePointer(window, client.Width / 2, client.Height / 2);

        bool RowText(VisualFrame frame, int row)
        {
            var label = new Region(scale.Pixels(29), scale.Pixels(163 + row * 31),
                scale.Pixels(106), scale.Pixels(23));
            return label.Count(frame, DraculaInk, 32) >= scale.Pixels(10);
        }

        bool HasRows(VisualFrame frame, int count)
        {
            for (int row = 0; row < count; row++)
            {
                if (!RowText(frame, row)) return false;
            }
            return !RowText(frame, count);
        }

        bool Loading(VisualFrame frame)
        {
            var right = new Region(frame.Width - scale.Pixels(92), frame.Height - scale.Pixels(24),
                scale.Pixels(89), scale.Pixels(17));
            return right.Count(frame, DraculaAccent, 8) + right.Count(frame, DraculaBorder, 8)
                > scale.Pixels(28) * scale.Pixels(3);
        }

        object Measure(string phase, string pattern, int expected)
        {
            desktop.Chord(window, ConsoleModifiers.Control, 'F');
            int logOffset = desktop.ReadStandardError().Length;
            // Every proper prefix starts an unclosed group. Only the last character forms a query.
            long typing = Stopwatch.GetTimestamp();
            desktop.TypeText(window, pattern[..^1]);
            long committed = Stopwatch.GetTimestamp();
            desktop.TypeText(window, pattern[^1..]);
            FrameMarker? first = null;
            FrameMarker? final = null;
            double? firstPaint = null;
            while (Stopwatch.GetElapsedTime(committed) < TimeSpan.FromSeconds(65))
            {
                string log = desktop.ReadStandardError();
                double observed = Stopwatch.GetElapsedTime(committed).TotalMilliseconds;
                foreach (Match match in SearchFrame.Matches(log, logOffset))
                {
                    int count = int.Parse(match.Groups[3].Value, CultureInfo.InvariantCulture);
                    if (count == 0 || count > expected) continue;
                    double appMs = double.Parse(match.Groups[2].Value, CultureInfo.InvariantCulture);
                    if (match.Groups[1].Value == "first") first ??= new(appMs, observed, count);
                    if (match.Groups[1].Value == "final" && count == expected) final ??= new(appMs, observed, count);
                }
                logOffset = log.LastIndexOf('\n') + 1;

                if ((first != null && firstPaint == null || final != null)
                    && CaptureSearchWindow(window) is { } frame)
                {
                    double painted = Stopwatch.GetElapsedTime(committed).TotalMilliseconds;
                    if (first is { } preview && HasRows(frame, preview.Count)) firstPaint ??= painted;
                    if (final is { } complete && HasRows(frame, expected) && !Loading(frame))
                    {
                        double fullInput = Stopwatch.GetElapsedTime(typing, committed).TotalMilliseconds + painted;
                        frame.Save(Path.Combine(artifacts, $"{phase}-all-results.png"));
                        return new
                        {
                            query = pattern,
                            rows = expected,
                            typing_to_all_results_rendered_ms = fullInput,
                            last_input_to_all_results_rendered_ms = painted,
                            last_input_to_first_visible_capture_ms = firstPaint ?? painted,
                            last_input_to_first_frame_marker_ms = first?.ObservedMs,
                            last_input_to_final_frame_marker_ms = complete.ObservedMs,
                            scheduled_to_first_frame_callback_ms = first?.ScheduledMs,
                            scheduled_to_final_frame_callback_ms = complete.ScheduledMs,
                        };
                    }
                }
                Thread.Sleep(4);
            }
            string lastMarkers = $"first={first}, final={final}";
            throw new TimeoutException($"C: {phase} search did not render {expected} confirmed rows ({lastMarkers}).");
        }

        object cold = Measure("first-query", @"(?:^taskmgr\.exe$)", 10);
        object warm = Measure("second-query", @"(?:^fsutil\.exe$)", 9);
        RequireCleanExit(desktop, 12000);
        File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "stderr.log"));
        using var binary = File.OpenRead(Path.Combine(artifacts, "altove.exe"));
        File.WriteAllText(Path.Combine(artifacts, "search-render-timing.json"), JsonSerializer.Serialize(new
        {
            scope = @"C:\",
            binary_sha256 = Convert.ToHexString(SHA256.HashData(binary)),
            seeded_profile = !string.IsNullOrEmpty(profile),
            search_index_memory_mib = memoryMiB,
            search_index_disk_gib = diskIndexGiB,
            first_query = cold,
            second_query = warm,
        }, new JsonSerializerOptions { WriteIndented = true }));
    }

    private static VisualFrame? CaptureSearchWindow(IntPtr window)
    {
        try { return VisualCapture.Capture(window); }
        catch (System.ComponentModel.Win32Exception) { return null; }
        catch (InvalidOperationException) { return null; }
    }
}
