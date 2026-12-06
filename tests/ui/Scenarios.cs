#nullable enable

using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;
using System.Threading;

namespace Altove.UiTests
{
    public static class Scenarios
    {
        private const int DraculaSurface = 0x282a36;
        private const int DraculaPanel = 0x21222c;
        private const int DraculaBorder = 0x565a70;
        private const int DraculaInk = 0xf8f8f2;
        private const int DraculaMuted = 0xbfc0cf;
        private const int DraculaAccent = 0xbd93f9;
        private const int DarkAccent = 0x79d4d1;
        private const int GitHubLightSurface = 0xffffff;
        private const int GitHubLightPanel = 0xf6f8fa;
        private const int GitHubLightAccent = 0x075ebf;
        private const int Escape = 0x1b;
        private const string DraculaSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"altove\",\"sidebar\":false}";
        private const string NativeSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"windows_classic\",\"sidebar\":false}";

        public static void Run(string name, string executable, string artifactDirectory)
        {
            switch (name)
            {
                case "ContextMenu":
                    ContextMenu(executable, artifactDirectory);
                    break;
                case "ThemeGroups":
                    ThemeGroups(executable, artifactDirectory);
                    break;
                case "NativeMenu":
                    NativeMenu(executable, artifactDirectory);
                    break;
                default:
                    throw new ArgumentException("Unknown UI scenario: " + name, nameof(name));
            }
        }

        private static void ContextMenu(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "empty-folder")).FullName;
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("empty-folder");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int x = scale.Pixels(320);
            int y = scale.Pixels(220);
            var popup = new Region(x, y, scale.Pixels(208), scale.Pixels(200));
            var leading = new Region(x + scale.Pixels(12), y + scale.Pixels(5),
                scale.Pixels(17), scale.Pixels(164));
            var labels = new Region(x + scale.Pixels(36), y + scale.Pixels(5),
                scale.Pixels(128), scale.Pixels(164));

            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            VisualFrame before = WaitForFrame(window, artifacts, "before",
                frame => popup.Count(frame, DraculaSurface) > popup.Area / 2
                    ? null : "The empty file pane did not render in Dracula.");

            desktop.Click(window, x, y, right: true);
            WaitForFrame(window, artifacts, "menu-dracula", frame =>
            {
                if (popup.Count(frame, DraculaBorder) < popup.Count(before, DraculaBorder) + 40)
                    return "The popup's Dracula border was missing.";
                if (popup.Count(frame, DraculaSurface) < popup.Area / 2)
                    return "The popup did not use the Dracula surface.";
                if (leading.Count(frame, DraculaInk, 24) < 20)
                    return "The left column did not render the menu icons.";
                if (labels.Count(frame, DraculaInk, 24) < 30)
                    return "The popup did not render readable Dracula-colored labels.";
                return null;
            });

            desktop.Key(window, Escape);
            WaitForFrame(window, artifacts, "menu-dismissed",
                frame => popup.Count(frame, DraculaBorder) <= popup.Count(before, DraculaBorder) + 10
                    ? null : "Escape did not remove the rendered popup.");
            RequireCleanExit(desktop);
        }

        private static void ThemeGroups(string executable, string artifacts)
        {
            using var desktop = new PrivateDesktop(executable, null, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int dialogLeft = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int dialogTop = Math.Max(scale.Pixels(16), (client.Height - scale.Pixels(650)) / 2);
            int dialogWidth = Math.Min(scale.Pixels(840), client.Width - 2 * dialogLeft);
            int dialogHeight = Math.Min(scale.Pixels(650), client.Height - 2 * dialogTop);
            var header = new Region(dialogLeft + scale.Pixels(12), dialogTop + scale.Pixels(7),
                dialogWidth - scale.Pixels(24), scale.Pixels(36));
            var body = new Region(dialogLeft + scale.Pixels(160), dialogTop + scale.Pixels(62),
                dialogWidth - scale.Pixels(184), dialogHeight - scale.Pixels(80));

            desktop.Click(window, client.Width - scale.Pixels(30), scale.Pixels(108));
            WaitForFrame(window, artifacts, "theme-groups", frame =>
            {
                if (header.Count(frame, DraculaPanel) < header.Area / 5)
                    return "The settings header did not render in Dracula.";
                int light = body.FindFirstRow(frame, GitHubLightAccent);
                int dark = body.FindFirstRow(frame, DarkAccent);
                if (light < 0 || dark < 0)
                    return "The light and dark theme swatches were not both visible.";
                if (dark - light < scale.Pixels(25))
                    return "The dark preset did not render below the light preset.";
                if (!HasThemeHeading(frame, dialogLeft, light, scale) ||
                    !HasThemeHeading(frame, dialogLeft, dark, scale))
                    return "The separate light and dark theme headings did not render.";
                return null;
            });

            desktop.TypeText(window, "GitHub Light");
            VisualFrame search = WaitForFrame(window, artifacts, "theme-search", frame =>
            {
                int light = body.FindFirstRow(frame, GitHubLightAccent);
                if (light < 0)
                    return "The search did not display the GitHub Light swatch.";
                if (!HasThemeHeading(frame, dialogLeft, light, scale))
                    return "The light theme heading did not render in search results.";
                return body.FindFirstRow(frame, DraculaAccent) < 0
                    ? null : "The dark group remained visible in the light-only search.";
            });

            int cardY = body.FindFirstRow(search, GitHubLightAccent);
            desktop.Click(window, dialogLeft + scale.Pixels(226), cardY + scale.Pixels(3));
            WaitForFrame(window, artifacts, "theme-applied", frame =>
            {
                if (header.Count(frame, GitHubLightPanel) < header.Area / 5)
                    return "Selecting GitHub Light did not repaint the header.";
                return body.Count(frame, GitHubLightSurface) > body.Area / 2
                    ? null : "Selecting GitHub Light did not repaint the settings surface.";
            });
            WaitForState(() => File.Exists(desktop.PreferencesPath)
                && Regex.IsMatch(ReadShared(desktop.PreferencesPath), "\"theme\"\\s*:\\s*\"github_light\""),
                "GitHub Light was rendered but was not saved.");
            RequireCleanExit(desktop);
        }

        private static bool HasThemeHeading(VisualFrame frame, int dialogLeft, int swatchRow, Scale scale)
        {
            // Group headings use muted text directly above the cards. A flat list of cards
            // could have both swatch colors, so the swatches alone cannot establish grouping.
            var heading = new Region(dialogLeft + scale.Pixels(160), swatchRow - scale.Pixels(33),
                scale.Pixels(98), scale.Pixels(20));
            return heading.Count(frame, DraculaMuted, 18) >= 28;
        }

        private static void NativeMenu(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "native-folder")).FullName;
            using var desktop = new PrivateDesktop(executable, folder, artifacts, NativeSettings);
            IntPtr window = desktop.WaitForWindow("native-folder");
            var scale = new Scale(desktop.Client(window).Dpi);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            desktop.Click(window, scale.Pixels(320), scale.Pixels(220), right: true);

            IntPtr menu = IntPtr.Zero;
            var timer = Stopwatch.StartNew();
            do
            {
                menu = desktop.FindNativeMenu();
                if (menu != IntPtr.Zero)
                    break;
                Thread.Sleep(50);
            } while (timer.ElapsedMilliseconds < 5000);
            if (menu == IntPtr.Zero)
            {
                if (desktop.ReadStandardError().Contains("altove_perf native_menu_prepared "))
                    throw new InvalidOperationException("Windows prepared the menu without displaying it on the private desktop. "
                        + "Use the runner's default build or supply an executable built with --features ui-test-visuals.");
                throw new InvalidOperationException("Windows did not prepare or display a native menu on the private desktop.");
            }

            uint colorRef = GetSysColor(7); // COLOR_MENUTEXT
            int ink = (int)(((colorRef & 255) << 16) | (colorRef & 0xff00) | ((colorRef >> 16) & 255));
            WaitForFrame(menu, artifacts, "menu-native", frame =>
            {
                if (frame.Width < scale.Pixels(96) || frame.Height < scale.Pixels(100))
                    return "The native popup did not lay out the Altove and Windows actions.";
                var icons = new Region(scale.Pixels(6), scale.Pixels(4),
                    scale.Pixels(22), scale.Pixels(92));
                var labels = new Region(scale.Pixels(32), scale.Pixels(4),
                    Math.Min(scale.Pixels(160), frame.Width - scale.Pixels(38)), scale.Pixels(92));
                if (icons.Count(frame, ink, 20) < 24)
                    return "Windows did not render the left-side Altove action icons.";
                return labels.Count(frame, ink, 20) >= 60
                    ? null : "Windows did not render the native menu labels.";
            });
            desktop.DismissNativeMenu(menu);
            WaitForState(() => desktop.FindNativeMenu() == IntPtr.Zero,
                "Cancelling the native menu did not remove its window.");
            RequireCleanExit(desktop);
        }

        [DllImport("user32.dll")]
        private static extern uint GetSysColor(int index);

        private static string ReadShared(string path)
        {
            using var stream = new FileStream(path, FileMode.Open, FileAccess.Read,
                FileShare.ReadWrite | FileShare.Delete);
            using var reader = new StreamReader(stream);
            return reader.ReadToEnd();
        }

        private static void WaitForState(Func<bool> ready, string error)
        {
            var timer = Stopwatch.StartNew();
            do
            {
                if (ready())
                    return;
                Thread.Sleep(50);
            } while (timer.ElapsedMilliseconds < 5000);
            throw new InvalidOperationException(error);
        }

        private static VisualFrame WaitForFrame(IntPtr window, string artifacts, string name,
            Func<VisualFrame, string?> mismatch)
        {
            var timer = Stopwatch.StartNew();
            VisualFrame? lastFrame = null;
            string? lastError = null;
            do
            {
                VisualFrame frame;
                try
                {
                    frame = VisualCapture.Capture(window);
                }
                catch (Exception error) when (error is System.ComponentModel.Win32Exception or InvalidOperationException)
                {
                    lastError = error.Message;
                    Thread.Sleep(75);
                    continue;
                }
                lastFrame = frame;
                lastError = mismatch(frame);
                if (lastError == null)
                {
                    frame.Save(Path.Combine(artifacts, name + ".png"));
                    return frame;
                }
                Thread.Sleep(75);
            } while (timer.ElapsedMilliseconds < 5000);
            lastFrame?.Save(Path.Combine(artifacts, name + "-failed.png"));
            throw new InvalidOperationException(name + ": " + lastError);
        }

        private static void RequireCleanExit(PrivateDesktop desktop)
        {
            int code = desktop.Close();
            if (code != 0)
                throw new InvalidOperationException("Altove exited with code " + code + ".");
            if (PrivateDesktop.ActiveInputDesktop() != desktop.InputDesktopBefore)
                throw new InvalidOperationException("The input desktop changed during the test.");
        }

        private readonly struct Scale
        {
            private readonly double factor;

            public Scale(uint dpi) => factor = (dpi == 0 ? 96 : dpi) / 96.0;

            public int Pixels(int logical) => (int)Math.Round(logical * factor);
        }

        private readonly struct Region
        {
            private readonly int x;
            private readonly int y;
            private readonly int width;
            private readonly int height;

            public Region(int x, int y, int width, int height)
            {
                this.x = x;
                this.y = y;
                this.width = width;
                this.height = height;
            }

            public int Area => width * height;

            public int Count(VisualFrame image, int rgb, int tolerance = 0) =>
                image.CountColor(x, y, width, height, rgb, tolerance);

            public int FindFirstRow(VisualFrame image, int rgb)
            {
                if (Count(image, rgb, 2) < 8)
                    return -1;
                for (int row = y; row < y + height; row++)
                    if (image.CountColor(x, row, width, 1, rgb, 2) >= 3)
                        return row;
                return -1;
            }
        }
    }
}
