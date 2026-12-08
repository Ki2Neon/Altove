#nullable enable

using System;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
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

    private sealed record RestartRenderFixture(
        string ExactPattern, string PartialPattern, int PartialRows, bool KeepWatcher, bool ExpireWatcher);

    private static void CDriveSearchRender(string executable, string artifacts, string? profile, int diskIndexGiB)
    {
        const int memoryMiB = 32_768;
        string? fixturePath = Environment.GetEnvironmentVariable("ALTOVE_SEARCH_RESTART_RENDER_FIXTURE");
        var fixture = fixturePath == null ? null
            : JsonSerializer.Deserialize<RestartRenderFixture>(File.ReadAllText(fixturePath))
                ?? throw new InvalidOperationException("The restart render workload is missing.");
        if (fixture != null && (fixture.PartialRows is < 1 or > 10 || fixture.ExpireWatcher && !fixture.KeepWatcher))
            throw new InvalidOperationException("Invalid restart render workload.");
        string watchSetting = fixture?.KeepWatcher == true ? "true" : "false";
        string settings = DraculaSettings[..^1]
            + $",\"search_index_memory_mib\":{memoryMiB},\"search_index_disk_gib\":{diskIndexGiB},\"watch_search_after_exit\":{watchSetting}}}";
        using var desktop = new PrivateDesktop(executable, @"C:\", artifacts, settings,
            isolatedProfile: string.IsNullOrEmpty(profile) ? null : profile, searchBenchmark: true);
        IntPtr window = IntPtr.Zero;
        WindowClient client = default;
        Scale scale = default;

        int ButtonCenter(int right) => client.Width - scale.Pixels(right);
        bool Enabled(VisualFrame frame, int right)
        {
            var area = new Region(ButtonCenter(right) - scale.Pixels(10), scale.Pixels(62),
                scale.Pixels(20), scale.Pixels(16));
            return area.Count(frame, DraculaSelected, 8) > area.Area / 2;
        }
        void PrepareWindow()
        {
            window = desktop.WaitForWindow();
            WaitForWatchedListing(desktop);
            client = desktop.Client(window);
            scale = new Scale(client.Dpi);
            if (client.Height < scale.Pixels(540))
                throw new InvalidOperationException("The C: search benchmark needs room to render all result rows.");
            desktop.Click(window, ButtonCenter(56), scale.Pixels(70)); // Regex
            desktop.Click(window, ButtonCenter(19), scale.Pixels(70)); // Nested search
            WaitForState(() => CaptureSearchWindow(window) is { } frame && Enabled(frame, 56) && Enabled(frame, 19),
                "The private desktop did not enable regex and nested C: search.");
            desktop.MovePointer(window, client.Width / 2, client.Height / 2);
        }

        bool RowText(VisualFrame frame, int row)
        {
            var label = new Region(scale.Pixels(29), scale.Pixels(163 + row * 31),
                scale.Pixels(106), scale.Pixels(23));
            return label.Count(frame, DraculaInk, 32) >= scale.Pixels(10);
        }

        bool HasAtLeastRows(VisualFrame frame, int count)
        {
            for (int row = 0; row < count; row++)
            {
                if (!RowText(frame, row)) return false;
            }
            return true;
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
                    bool boundedFrame = !RowText(frame, expected);
                    // Another preview may grow the result between the first frame marker and capture.
                    if (first is { } preview && boundedFrame && HasAtLeastRows(frame, preview.Count))
                        firstPaint ??= painted;
                    if (final is { } complete && boundedFrame && HasAtLeastRows(frame, expected) && !Loading(frame))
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

        PrepareWindow();
        object cold;
        object warm;
        object? primer = null;
        int[] workers = Array.Empty<int>();
        double? primeCloseMs = null;
        double? partialCloseMs = null;
        long residentBytes = 0;
        int closeTimeout = fixture?.KeepWatcher == true ? 40000 : 12000;
        if (fixture is null)
        {
            cold = Measure("first-query", @"(?:^taskmgr\.exe$)", 10);
            warm = Measure("second-query", @"(?:^fsutil\.exe$)", 9);
        }
        else
        {
            primer = Measure("prime", fixture.PartialPattern, fixture.PartialRows);
            long closing = Stopwatch.GetTimestamp();
            RequireCleanExit(desktop, closeTimeout);
            primeCloseMs = Stopwatch.GetElapsedTime(closing).TotalMilliseconds;
            File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "prime-stderr.log"));
            (workers, residentBytes) = desktop.BackgroundHelpers();
            if (fixture.KeepWatcher && workers.Length == 0)
                throw new InvalidOperationException("The opt-in watcher did not survive closure of the first Altove process.");
            if (fixture.ExpireWatcher)
                desktop.StopBackgroundHelpers();

            desktop.RestartAfterExit(@"C:\");
            PrepareWindow();
            cold = Measure("first-query", fixture.PartialPattern, fixture.PartialRows);
            closing = Stopwatch.GetTimestamp();
            RequireCleanExit(desktop, closeTimeout);
            partialCloseMs = Stopwatch.GetElapsedTime(closing).TotalMilliseconds;
            File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "partial-stderr.log"));
            if (fixture.KeepWatcher && !fixture.ExpireWatcher
                && !workers.Intersect(desktop.BackgroundHelpers().Pids).Any())
                throw new InvalidOperationException("The watcher was replaced during the measured restart.");

            if (fixture.ExpireWatcher)
                desktop.StopBackgroundHelpers();
            desktop.RestartAfterExit(@"C:\");
            PrepareWindow();
            warm = Measure("second-query", fixture.ExactPattern, 1);
        }
        long finalClosing = Stopwatch.GetTimestamp();
        RequireCleanExit(desktop, closeTimeout);
        double finalCloseMs = Stopwatch.GetElapsedTime(finalClosing).TotalMilliseconds;
        if (fixture is { KeepWatcher: true, ExpireWatcher: false }
            && !workers.Intersect(desktop.BackgroundHelpers().Pids).Any())
            throw new InvalidOperationException("The watcher did not survive the measured exact-search restart.");
        File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "stderr.log"));
        using var binary = File.OpenRead(Path.Combine(artifacts, "altove.exe"));
        string cacheDirectory = Path.Combine(Path.GetDirectoryName(desktop.PreferencesPath)!, "search-cache");
        File.WriteAllText(Path.Combine(artifacts, "search-render-timing.json"), JsonSerializer.Serialize(new
        {
            scope = @"C:\",
            binary_sha256 = Convert.ToHexString(SHA256.HashData(binary)),
            seeded_profile = !string.IsNullOrEmpty(profile),
            search_index_memory_mib = memoryMiB,
            search_index_disk_gib = diskIndexGiB,
            restart = fixture != null,
            watch_requested = fixture?.KeepWatcher,
            watch_expired = fixture?.ExpireWatcher,
            watch_pids = workers,
            watch_working_set_bytes = residentBytes,
            name_index_bytes = Directory.Exists(cacheDirectory)
                ? new DirectoryInfo(cacheDirectory).EnumerateFiles("names-v*.redb").Sum(file => file.Length) : 0,
            close_ms = new { prime = primeCloseMs, partial = partialCloseMs, final = finalCloseMs },
            prime_query = primer,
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
