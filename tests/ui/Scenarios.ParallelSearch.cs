#nullable enable

using System;
using System.Collections.Generic;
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
    private static readonly Regex OrderedSearch = new(
        @"(?m)^altove_perf search_ordered_digest ([0-9]+) ([0-9a-f]{16})\r?$");
    private static readonly Regex SearchPipeline = new(
        @"(?m)^altove_perf search_pipeline ([0-9.]+) ([0-9.]+) ([0-9.]+) ([0-9.]+) ([0-9]+)\r?$");
    private static readonly Regex SearchRestore = new(
        @"(?m)^altove_perf search_checkpoint_restored ([0-9.]+) ([0-9]+)\r?$");
    private static readonly Regex MftPrepare = new(
        @"(?m)^altove_perf search_mft_prepare (ready|unavailable) [0-9]+(?:\.[0-9]+)?\r?$");
    private static readonly Regex PostingPrepare = new(
        @"(?m)^altove_perf search_mft_postings_prepare (ready|unavailable) ([0-9.]+)\r?$");
    private static readonly Regex PostingFinal = new(
        @"(?m)^altove_perf search_mft_posting_final ([0-9.]+) ([0-9]+)\r?$");

    private sealed record ParallelRenderCase(string Id, string Query, bool Regex, int Rows);
    private sealed record ParallelMftReplay(string MissReplacement);
    private sealed record ParallelRenderFixture(
        string Id, string Query, bool Regex, int Rows, string Mode, string[] Phases, bool Seeded,
        ParallelRenderCase[]? Queries = null, string? SearchBackend = null, ParallelMftReplay? Replay = null,
        int MemoryMiB = 0, bool MftPostings = false);

    private static void ApplyMftReplay(string profile, ParallelRenderCase query, ParallelMftReplay replay)
    {
        static bool FixtureName(string? name) => name is { Length: 36 }
            && name.EndsWith(".txt", StringComparison.Ordinal)
            && Guid.TryParseExact(name[..^4], "N", out _);
        if (query.Regex || !FixtureName(query.Query) || !FixtureName(replay.MissReplacement)
            || query.Query.Equals(replay.MissReplacement, StringComparison.OrdinalIgnoreCase)
            || (query.Id, query.Rows) is not (("exact", 2) or ("miss", 0)))
            throw new InvalidOperationException("Invalid MFT replay names or result count.");

        var local = new DirectoryInfo(profile);
        var run = local.Parent?.Parent
            ?? throw new InvalidOperationException("The replay profile must be inside the trial.");
        if (local.Name != "local" || !Regex.IsMatch(run.Name, @"^\d{8}-\d{6}-[0-9a-f]{7}$")
            || !string.Equals(run.Root.FullName, @"C:\", StringComparison.OrdinalIgnoreCase))
            throw new InvalidOperationException("The replay must use a generated profile on the C: drive.");

        static void CheckDirectory(string path)
        {
            const FileAttributes mask = FileAttributes.Directory | FileAttributes.ReparsePoint;
            if ((File.GetAttributes(path) & mask) != FileAttributes.Directory)
                throw new InvalidOperationException("A replay path is not an ordinary directory.");
        }
        for (DirectoryInfo? directory = local; directory != null; directory = directory.Parent)
            CheckDirectory(directory.FullName);
        string fixture = Path.Combine(run.FullName, "fixture");
        string sourceDirectory = Path.Combine(fixture, "replay-source");
        string destination = Path.Combine(fixture, "replay-destination");
        string creation = Path.Combine(fixture, "replay-creation");
        foreach (string directory in new[] { fixture, sourceDirectory, destination, creation })
            CheckDirectory(directory);

        bool hit = query.Id == "exact";
        string source = Path.Combine(sourceDirectory, query.Query);
        if ((File.GetAttributes(source) & (FileAttributes.Directory | FileAttributes.ReparsePoint)) != 0)
            throw new InvalidOperationException("A replay input is not an ordinary file.");
        File.Move(source, Path.Combine(destination, hit ? "prefix-" + query.Query : replay.MissReplacement));
        if (hit)
            using (File.Open(Path.Combine(creation, query.Query), FileMode.CreateNew, FileAccess.Write)) { }
    }

    private static void ParallelSearchRender(string executable, string artifacts, string? profile, int diskIndexGiB)
    {
        const int closeTimeout = 40_000;
        const string scope = @"C:\";
        string workloadPath = Environment.GetEnvironmentVariable("ALTOVE_PARALLEL_RENDER_FIXTURE")
            ?? throw new InvalidOperationException("The parallel render workload is missing.");
        var workload = JsonSerializer.Deserialize<ParallelRenderFixture>(File.ReadAllText(workloadPath))
            ?? throw new InvalidOperationException("The parallel render workload is empty.");
        string? mftExperiment = Environment.GetEnvironmentVariable("ALTOVE_TEST_MFT_FINAL");
        var single = new ParallelRenderCase(workload.Id, workload.Query, workload.Regex, workload.Rows);
        ParallelRenderCase[] cases = workload.Queries ?? new[] { single };
        bool grouped = workload.Queries != null;
        bool restart = workload.Phases.Contains("restart");
        if (string.IsNullOrWhiteSpace(profile) || cases.Length == 0 || workload.MemoryMiB is not (0 or 180 or 32768)
            || cases.Any(query => query.Rows is < 0 or > 100 || string.IsNullOrEmpty(query.Query)
                || !Regex.IsMatch(query.Id, "^[a-z]+$"))
            || cases.Select(query => query.Id).Distinct().Count() != cases.Length
            || workload.Phases.Length == 0 || workload.Phases.Any(phase => phase is not ("clean" or "restart" or "warm"))
            || ((grouped || workload.Seeded) && workload.Phases.Contains("clean")) || (grouped && !restart)
            || workload.SearchBackend is not (null or "directory" or "mft")
            || (workload.MftPostings && (workload.SearchBackend == null || mftExperiment != null || diskIndexGiB == 0))
            || (workload.Replay != null && (grouped || workload.Seeded || diskIndexGiB != 0
                || !workload.Phases.SequenceEqual(new[] { "clean" }) || workload.SearchBackend == null
                || (workload.SearchBackend == "mft" && mftExperiment != "prepared")))
            || (workload.SearchBackend != null && !IsUserAnAdmin()))
            throw new InvalidOperationException("Invalid parallel render workload or profile.");
        string backend = workload.SearchBackend == null ? "" : $",\"search_backend\":\"{workload.SearchBackend}\"";
        string settings = DraculaSettings[..^1]
            + $",\"search_index_memory_mib\":{workload.MemoryMiB},\"search_index_disk_gib\":{diskIndexGiB},\"watch_search_after_exit\":{(restart ? "true" : "false")}{backend}}}";
        using var desktop = new PrivateDesktop(executable, scope, artifacts, settings,
            isolatedProfile: profile, searchBenchmark: true,
            useLinkedLimitedToken: workload.SearchBackend == "directory");
        var samples = new List<object>();
        IntPtr window = IntPtr.Zero;
        WindowClient client = default;
        Scale scale = default;

        bool ToggleOn(VisualFrame frame, int offset)
        {
            var region = new Region(client.Width - scale.Pixels(offset + 10), scale.Pixels(62),
                scale.Pixels(20), scale.Pixels(16));
            return region.Count(frame, DraculaSelected, 8) > region.Area / 2;
        }

        void PrepareWindow(ParallelRenderCase query)
        {
            window = desktop.WaitForWindow();
            WaitForWatchedListing(desktop);
            client = desktop.Client(window);
            scale = new Scale(client.Dpi);
            if (client.Height < scale.Pixels(540))
                throw new InvalidOperationException("The C: benchmark needs at least 540 logical pixels of height.");
            if (query.Regex)
                desktop.Click(window, client.Width - scale.Pixels(56), scale.Pixels(70));
            desktop.Click(window, client.Width - scale.Pixels(19), scale.Pixels(70));
            desktop.MovePointer(window, client.Width / 2, client.Height / 2);
            WaitForState(() => CaptureSearchWindow(window) is { } frame
                && ToggleOn(frame, 56) == query.Regex && ToggleOn(frame, 19),
                "The private desktop did not configure the C: search options.");
            string modeMarker = $"altove_perf search_parallel_mode {workload.Mode}";
            if (!desktop.ReadStandardError().Split('\n').Any(line => line.TrimEnd('\r') == modeMarker))
                throw new InvalidOperationException($"Missing benchmark mode marker '{modeMarker}'. Build with --features search-perf.");
            if (workload.SearchBackend == "mft" && (mftExperiment == "prepared" || workload.MftPostings))
            {
                var marker = workload.MftPostings ? PostingPrepare : MftPrepare;
                long started = Stopwatch.GetTimestamp();
                Match preparation = marker.Match(desktop.ReadStandardError());
                while (!preparation.Success)
                {
                    if (Stopwatch.GetElapsedTime(started) >= TimeSpan.FromSeconds(workload.MftPostings ? 55 : 40))
                        throw new TimeoutException("The MFT preparation did not report its outcome before input.");
                    Thread.Sleep(20);
                    preparation = marker.Match(desktop.ReadStandardError());
                }
                if (workload.Replay != null && preparation.Groups[1].Value != "ready")
                    throw new InvalidOperationException("The MFT snapshot was unavailable before the replay.");
            }
        }

        bool RowText(VisualFrame frame, int row)
        {
            var region = new Region(scale.Pixels(29), scale.Pixels(163 + row * 31),
                scale.Pixels(106), scale.Pixels(23));
            return region.Count(frame, DraculaInk, 32) >= scale.Pixels(10);
        }

        bool Loading(VisualFrame frame)
        {
            var region = new Region(frame.Width - scale.Pixels(92), frame.Height - scale.Pixels(24),
                scale.Pixels(89), scale.Pixels(17));
            return region.Count(frame, DraculaAccent, 8) + region.Count(frame, DraculaBorder, 8)
                > scale.Pixels(28) * scale.Pixels(3);
        }

        bool HasRows(VisualFrame frame, int count, int capacity, bool exact)
        {
            int required = Math.Min(count, capacity);
            for (int row = 0; row < required; row++)
            {
                if (!RowText(frame, row)) return false;
            }
            return !exact || count >= capacity || !RowText(frame, count);
        }

        object Measure(ParallelRenderCase query, string phase, string directory)
        {
            desktop.Chord(window, ConsoleModifiers.Control, 'F');
            // Give the private event queue time to apply focus before measuring input.
            Thread.Sleep(80);
            int initialOffset = desktop.ReadStandardError().Length;
            int offset = initialOffset;
            long started = Stopwatch.GetTimestamp();
            desktop.TypeText(window, query.Query);
            FrameMarker? first = null;
            FrameMarker? final = null;
            double? firstPaint = null;
            VisualFrame? firstPicture = null;
            while (Stopwatch.GetElapsedTime(started) < TimeSpan.FromSeconds(75))
            {
                string log = desktop.ReadStandardError();
                double observed = Stopwatch.GetElapsedTime(started).TotalMilliseconds;
                foreach (Match frame in SearchFrame.Matches(log, offset))
                {
                    int count = int.Parse(frame.Groups[3].Value, CultureInfo.InvariantCulture);
                    double appMs = double.Parse(frame.Groups[2].Value, CultureInfo.InvariantCulture);
                    if (frame.Groups[1].Value == "first" && count > 0 && count <= query.Rows)
                        first ??= new(appMs, observed, count);
                    if (frame.Groups[1].Value == "final" && count == query.Rows)
                        final ??= new(appMs, observed, count);
                }
                offset = log.LastIndexOf('\n') + 1;

                if ((first != null && firstPaint == null || final != null)
                    && CaptureSearchWindow(window) is { } picture)
                {
                    double painted = Stopwatch.GetElapsedTime(started).TotalMilliseconds;
                    int capacity = VisibleResultCapacity(picture.Height, scale);
                    if (firstPaint == null && first is { } batch && HasRows(picture, batch.Count, capacity, false))
                    {
                        firstPaint = painted;
                        firstPicture = picture;
                    }
                    if (final is { } complete && HasRows(picture, query.Rows, capacity, true) && !Loading(picture))
                    {
                        // Digest follows the final frame marker. Capture time excludes reading and saving it.
                        string confirmedLog = desktop.ReadStandardError();
                        Match? digest = OrderedSearch.Matches(confirmedLog, initialOffset).Cast<Match>()
                            .FirstOrDefault(match => HasCount(match.Groups[1].Value));
                        if (digest == null)
                        {
                            Thread.Sleep(4);
                            continue;
                        }
                        Match? pipeline = SearchPipeline.Matches(confirmedLog, initialOffset).Cast<Match>()
                            .FirstOrDefault(match => HasCount(match.Groups[5].Value));
                        Match restored = SearchRestore.Match(confirmedLog, initialOffset);
                        Match? posting = PostingFinal.Matches(confirmedLog, initialOffset).Cast<Match>()
                            .FirstOrDefault(match => HasCount(match.Groups[2].Value));
                        Match postingPreparation = PostingPrepare.Match(confirmedLog);
                        if (query.Rows > 0)
                            (firstPicture ?? picture).Save(Path.Combine(directory, phase + "-first.png"));
                        picture.Save(Path.Combine(directory, phase + "-final.png"));
                        return new
                        {
                            phase,
                            first_ms = query.Rows == 0 ? (double?)null : firstPaint ?? painted,
                            final_ms = painted,
                            first_callback_ms = first?.ScheduledMs,
                            final_callback_ms = complete.ScheduledMs,
                            rows = query.Rows,
                            viewport_rows = Math.Min(query.Rows, capacity),
                            gui_pid = desktop.ProcessId,
                            ordered_digest = digest.Groups[2].Value,
                            posting_ms = posting == null ? (double?)null : Duration(posting, 1),
                            posting_prepare_ms = postingPreparation.Success ? (double?)Duration(postingPreparation, 2) : null,
                            posting_reopened = confirmedLog.Contains("altove_perf search_mft_postings_reopen"),
                            checkpoint_restore_ms = restored.Success ? (double?)Duration(restored, 1) : null,
                            checkpoint_relisted_directories = restored.Success
                                ? (int?)int.Parse(restored.Groups[2].Value, CultureInfo.InvariantCulture) : null,
                            pipeline_ms = pipeline == null ? null : new
                            {
                                catalogue = Duration(pipeline, 1),
                                ranking = Duration(pipeline, 2),
                                verification = Duration(pipeline, 3),
                                fallback = Duration(pipeline, 4),
                            },
                        };
                    }
                }
                Thread.Sleep(4);
            }
            throw new TimeoutException($"C: {phase} / {query.Id} did not render {query.Rows} confirmed rows and a digest (first={first}, final={final}).");

            bool HasCount(string value) => int.Parse(value, CultureInfo.InvariantCulture) == query.Rows;
            static double Duration(Match match, int group) =>
                double.Parse(match.Groups[group].Value, CultureInfo.InvariantCulture);
        }

        object MeasureWarm(ParallelRenderCase query, string directory)
        {
            desktop.Chord(window, ConsoleModifiers.Control, 'F');
            desktop.Key(window, 0x08); // Ctrl+F selects the whole current query.
            WaitForState(() => CaptureSearchWindow(window) is { } frame && RowText(frame, 0) && !Loading(frame),
                "Clearing the first query did not return to the C: listing before warm input.");
            return Measure(query, "warm", directory);
        }

        void SaveTiming(ParallelRenderCase query, string directory, List<object> measured,
            int[] originalWatcher, long residentBytes, int[] watcherAfter, uint primePid)
        {
            using var binary = File.OpenRead(Path.Combine(artifacts, "altove.exe"));
            File.WriteAllText(Path.Combine(directory, "parallel-search-timing.json"), JsonSerializer.Serialize(new
            {
                scope,
                query.Id,
                workload.Mode,
                workload.Seeded,
                grouped_restart = grouped,
                prime_gui_pid = primePid,
                binary_sha256 = Convert.ToHexString(SHA256.HashData(binary)),
                watcher_pids = originalWatcher,
                watcher_pids_after = watcherAfter,
                watcher_working_set_bytes = residentBytes,
                samples = measured,
            }, new JsonSerializerOptions { WriteIndented = true }));
        }

        if (grouped)
        {
            ParallelRenderCase primer = cases.FirstOrDefault(query => query.Rows == 8) ?? cases[0];
            PrepareWindow(primer);
            uint primePid = desktop.ProcessId;
            _ = Measure(primer, "prime", artifacts);
            RequireCleanExit(desktop, closeTimeout);
            File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "initial-stderr.log"));
            var (initialWatcher, residentBytes) = desktop.BackgroundHelpers();
            if (initialWatcher.Length != 1)
                throw new InvalidOperationException("The grouped benchmark requires one live watcher after priming.");

            var failures = new List<string>();
            foreach (ParallelRenderCase query in cases)
            {
                string directory = Directory.CreateDirectory(Path.Combine(artifacts, query.Id)).FullName;
                var measured = new List<object>();
                desktop.RestartAfterExit(scope);
                try
                {
                    PrepareWindow(query);
                    measured.Add(Measure(query, "restart", directory));
                    if (workload.Phases.Contains("warm")) measured.Add(MeasureWarm(query, directory));
                }
                catch (TimeoutException error)
                {
                    failures.Add(error.Message);
                }
                finally
                {
                    RequireCleanExit(desktop, closeTimeout);
                    File.Copy(desktop.StandardErrorPath, Path.Combine(directory, "stderr.log"));
                    int[] watcherAfter = desktop.BackgroundHelpers().Pids;
                    SaveTiming(query, directory, measured, initialWatcher, residentBytes, watcherAfter, primePid);
                    if (!watcherAfter.SequenceEqual(initialWatcher))
                        throw new InvalidOperationException($"The original watcher was replaced during '{query.Id}'.");
                }
            }
            if (failures.Count != 0) throw new TimeoutException(string.Join(Environment.NewLine, failures));
            return;
        }

        PrepareWindow(single);
        if (workload.Replay != null)
            ApplyMftReplay(profile, single, workload.Replay);
        uint initialPid = desktop.ProcessId;
        object prime = Measure(single, workload.Phases.Contains("clean") ? "clean" : "prime", artifacts);
        if (workload.Phases.Contains("clean")) samples.Add(prime);
        int[] watcherPids = Array.Empty<int>();
        long watcherBytes = 0;
        if (restart)
        {
            RequireCleanExit(desktop, closeTimeout);
            File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "initial-stderr.log"));
            (watcherPids, watcherBytes) = desktop.BackgroundHelpers();
            if (watcherPids.Length == 0)
                throw new InvalidOperationException("The search watcher did not survive the measured UI exit.");
            desktop.RestartAfterExit(scope);
            PrepareWindow(single);
            samples.Add(Measure(single, "restart", artifacts));
            if (!watcherPids.Intersect(desktop.BackgroundHelpers().Pids).Any())
                throw new InvalidOperationException("The original watcher did not survive the restart.");
        }
        if (workload.Phases.Contains("warm")) samples.Add(MeasureWarm(single, artifacts));
        if (workload.SearchBackend == "mft" && !workload.MftPostings && mftExperiment is not ("1" or "prepared"))
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf search_mft_layout "),
                "The MFT layout did not report before the private Altove process closed.");
        RequireCleanExit(desktop, closeTimeout);
        File.Copy(desktop.StandardErrorPath, Path.Combine(artifacts, "stderr.log"));
        SaveTiming(single, artifacts, samples, watcherPids, watcherBytes, desktop.BackgroundHelpers().Pids, initialPid);
    }

    private static int VisibleResultCapacity(int height, Scale scale)
    {
        int rows = 0;
        while (scale.Pixels(163 + rows * 31 + 23 + 26) <= height) rows++;
        return rows;
    }
}
