using System;
using System.IO;
using System.Threading;

// The same external writer drives both engines. Named events keep its lifecycle out of the drive index.
public sealed class BenchmarkUpdates : IDisposable
{
    public const int UpdateIntervalMs = 150;
    public const int RoundIntervalMs = 750;

    private readonly string path;
    private readonly bool membership;
    private readonly EventWaitHandle start;
    private readonly EventWaitHandle firstUpdate;
    private readonly EventWaitHandle stop;
    private readonly ManualResetEvent finished = new ManualResetEvent(false);
    private readonly Thread worker;
    private int count;
    private Exception failure;

    public string StartName { get; }
    public string FirstUpdateName { get; }
    public string StopName { get; }

    public BenchmarkUpdates(string path, bool membership)
    {
        this.path = path;
        this.membership = membership;
        string prefix = "Local\\AltoveBenchmarkUpdates-" + Guid.NewGuid().ToString("N");
        StartName = prefix + "-start";
        FirstUpdateName = prefix + "-first";
        StopName = prefix + "-stop";
        start = new EventWaitHandle(false, EventResetMode.ManualReset, StartName);
        firstUpdate = new EventWaitHandle(false, EventResetMode.ManualReset, FirstUpdateName);
        stop = new EventWaitHandle(false, EventResetMode.ManualReset, StopName);
        worker = new Thread(Run) { IsBackground = true, Name = "Altove benchmark fixture updates" };
        worker.Start();
    }

    public void Begin()
    {
        start.Set();
        if (WaitHandle.WaitAny(new WaitHandle[] { firstUpdate, finished }, 5000) != 0)
            throw new InvalidOperationException("The benchmark writer did not complete its first update.", failure);
    }

    private void Run()
    {
        bool present = false;
        try
        {
            if (WaitHandle.WaitAny(new WaitHandle[] { stop, start }) == 0) return;

            do
            {
                if (!membership)
                {
                    // Never create or replace the already indexed metadata fixture.
                    using (var file = new FileStream(path, FileMode.Open, FileAccess.Write, FileShare.Read))
                        file.SetLength(count % 2 + 1);
                    File.SetLastWriteTimeUtc(path, DateTime.UtcNow);
                }
                else if (present)
                {
                    File.Delete(path);
                    present = false;
                }
                else
                {
                    using var file = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.Read);
                    present = true;
                    file.SetLength(1);
                }
                if (++count == 1) firstUpdate.Set();
            } while (!stop.WaitOne(UpdateIntervalMs));
        }
        catch (Exception error)
        {
            failure = error;
        }
        finally
        {
            try
            {
                if (present) File.Delete(path);
            }
            catch (Exception error)
            {
                failure ??= error;
            }
            finally
            {
                finished.Set();
            }
        }
    }

    public int Finish()
    {
        Stop();
        if (failure != null) throw new InvalidOperationException("Benchmark fixture update failed.", failure);
        if (count == 0) throw new InvalidOperationException("No controlled update ran during the benchmark.");
        return count;
    }

    private void Stop()
    {
        stop.Set();
        if (!worker.Join(5000)) throw new TimeoutException("The benchmark writer did not stop.");
    }

    public void Dispose()
    {
        Stop();
        finished.Dispose();
        stop.Dispose();
        firstUpdate.Dispose();
        start.Dispose();
    }
}
