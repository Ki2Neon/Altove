#nullable enable

using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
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
        private const string ThemedWindowsSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"altove_windows\",\"sidebar\":false}";
        private const string WorkspaceSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"sidebar\":true,\"details\":false}";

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
                case "ThemedWindowsMenu":
                    ThemedWindowsMenu(executable, artifactDirectory);
                    break;
                case "WorkspaceLayout":
                    WorkspaceLayout(executable, artifactDirectory);
                    break;
                case "ColumnInsertion":
                    ColumnInsertion(executable, artifactDirectory);
                    break;
                case "QuickAccess":
                    QuickAccess(executable, artifactDirectory);
                    break;
                case "WindowAndAddress":
                    WindowAndAddress(executable, artifactDirectory);
                    break;
                default:
                    throw new ArgumentException("Unknown UI scenario: " + name, nameof(name));
            }
        }

        private static void ThemedWindowsMenu(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "themed-folder")).FullName;
            File.WriteAllText(Path.Combine(folder, "sample.txt"), "Altove test");
            using var desktop = new PrivateDesktop(executable, folder, artifacts, ThemedWindowsSettings);
            IntPtr window = desktop.WaitForWindow("themed-folder");
            var scale = new Scale(desktop.Client(window).Dpi);
            int x = scale.Pixels(320);
            int y = scale.Pixels(220);
            var popup = new Region(x, y, scale.Pixels(200), scale.Pixels(180));
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            VisualFrame before = WaitForFrame(window, artifacts, "combined-before",
                frame => popup.Count(frame, DraculaSurface) > popup.Area / 2
                    ? null : "The themed file pane was not visible.");

            desktop.Click(window, x, y, right: true);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf context_menu_frame "),
                "The Altove part of the menu did not render.");
            WaitForState(() => Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf themed_menu_rows [1-9]\d*"),
                "The helper supplied no Windows menu items to the themed popup.");
            WaitForFrame(window, artifacts, "combined-menu", frame =>
                popup.Count(frame, DraculaBorder) > popup.Count(before, DraculaBorder) + 40
                    && popup.Count(frame, DraculaInk, 24) > 55
                    ? null : "The combined menu was not drawn in Dracula.");
            if (desktop.FindNativeMenu() != IntPtr.Zero)
                throw new InvalidOperationException("A native popup opened instead of the themed popup.");
            desktop.Key(window, Escape);
            WaitForFrame(window, artifacts, "combined-dismissed", frame =>
                popup.Count(frame, DraculaBorder) <= popup.Count(before, DraculaBorder) + 10
                    ? null : "The combined menu did not close.");
            RequireCleanExit(desktop);
        }

        private static void WorkspaceLayout(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "workspace-layout")).FullName;
            string settings = WorkspaceSettings.Replace("\"details\":false", "\"details\":true,\"preview\":true");
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("workspace-layout");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            var crossing = new Region(scale.Pixels(247), scale.Pixels(272), scale.Pixels(28), scale.Pixels(115));
            WaitForFrame(window, artifacts, "splitter-before", frame =>
                crossing.Count(frame, DraculaSurface) > crossing.Area * 3 / 4
                    ? null : "The workspace and sidebar fixture did not start at the expected boundary.");
            desktop.Drag(window, scale.Pixels(198), scale.Pixels(267),
                scale.Pixels(295), scale.Pixels(267));
            WaitForFrame(window, artifacts, "splitter-after", frame =>
                crossing.Count(frame, DraculaPanel) > crossing.Area / 2
                    ? null : "Dragging the splitter did not move the sidebar edge.");
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"pane_widths\"\\s*:\\s*\\{\\s*\"sidebar\"\\s*:\\s*(?:2[5-9]\\d|3\\d\\d)"),
                "The new sidebar width was not saved.");

            int right = client.Width - scale.Pixels(283);
            desktop.Drag(window, right, scale.Pixels(255), right - scale.Pixels(77), scale.Pixels(255));
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath), @"""info""\s*:\s*3[4-8]\d"),
                "The resized details and preview pane width was not saved.");
            var rightCrossing = new Region(client.Width - scale.Pixels(339), scale.Pixels(250),
                scale.Pixels(30), scale.Pixels(45));
            var divider = new Region(client.Width - scale.Pixels(205), scale.Pixels(302),
                scale.Pixels(120), scale.Pixels(90));
            VisualFrame wide = WaitForFrame(window, artifacts, "info-splitter-after", frame =>
                rightCrossing.Count(frame, DraculaPanel) > rightCrossing.Area / 2
                    && divider.FindFirstRow(frame, DraculaBorder) >= 0
                    ? null : "The info pane edge or its details divider did not render.");
            int dividerY = divider.FindFirstRow(wide, DraculaBorder);
            int dividerX = client.Width - scale.Pixels(150);
            desktop.Drag(window, dividerX, dividerY, dividerX, dividerY + scale.Pixels(57));
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath), @"""details""\s*:\s*2[2-5]\d"),
                "The new details and preview split height was not saved.");
            var shifted = new Region(dividerX - scale.Pixels(40), dividerY + scale.Pixels(51),
                scale.Pixels(80), scale.Pixels(12));
            WaitForFrame(window, artifacts, "details-splitter-after", frame =>
                shifted.FindFirstRow(frame, DraculaBorder) >= 0
                    ? null : "The divider between details and preview did not move.");
            RequireCleanExit(desktop);
        }

        private static void QuickAccess(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "quick-access-root")).FullName;
            string child = Directory.CreateDirectory(Path.Combine(artifacts, "quick-access-target")).FullName;
            string path = string.Join(",", child.Select(unit => (int)unit));
            string settings = WorkspaceSettings.Remove(WorkspaceSettings.Length - 1)
                + ",\"quick_access\":{\"entries\":[{\"id\":8,\"kind\":\"group\",\"name\":\"Fixture group\","
                + "\"children\":[{\"id\":9,\"kind\":\"folder\",\"path\":[" + path + "]}]}],\"next_id\":10}}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("quick-access-root");
            var scale = new Scale(desktop.Client(window).Dpi);
            var label = new Region(scale.Pixels(47), scale.Pixels(349), scale.Pixels(121), scale.Pixels(20));
            WaitForFrame(window, artifacts, "quick-expanded", frame =>
                label.Count(frame, DraculaInk, 30) > 25 ? null : "The nested shortcut did not render.");
            desktop.Click(window, scale.Pixels(69), scale.Pixels(327));
            WaitForFrame(window, artifacts, "quick-collapsed", frame =>
                label.Count(frame, DraculaInk, 30) <= 8 ? null : "Collapsing the group left the nested shortcut visible.");
            desktop.Click(window, scale.Pixels(69), scale.Pixels(327));
            WaitForFrame(window, artifacts, "quick-reopened", frame =>
                label.Count(frame, DraculaInk, 30) > 25 ? null : "Expanding the group did not restore its shortcut.");
            desktop.Click(window, scale.Pixels(90), scale.Pixels(361));
            desktop.WaitForWindow("quick-access-target");
            RequireCleanExit(desktop);
        }

        private static void ColumnInsertion(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "column-insertion")).FullName;
            File.WriteAllText(Path.Combine(folder, "fixture.txt"), "Altove test");
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("column-insertion");
            var scale = new Scale(desktop.Client(window).Dpi);
            int y = scale.Pixels(158);
            var leftEdge = new Region(scale.Pixels(7), scale.Pixels(148), scale.Pixels(6), scale.Pixels(25));
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            VisualFrame before = WaitForFrame(window, artifacts, "column-before", frame =>
                leftEdge.Count(frame, DraculaPanel) > leftEdge.Area / 2
                    ? null : "The detail column header was not rendered.");
            desktop.Drag(window, scale.Pixels(610), y, scale.Pixels(118), y, beforeRelease: () =>
                WaitForFrame(window, artifacts, "column-insertion-line", frame =>
                    leftEdge.Count(frame, DraculaAccent) >= leftEdge.Count(before, DraculaAccent) + scale.Pixels(25)
                        ? null : "Dragging to the start of the first column did not draw the insertion line."));
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"columns\"\\s*:\\s*\\[\\s*\\{\\s*\"column\"\\s*:\\s*\"kind\""),
                "The type column was not persisted as the first column.");
            WaitForFrame(window, artifacts, "column-after", frame =>
                leftEdge.Count(frame, DraculaAccent) <= leftEdge.Count(before, DraculaAccent) + scale.Pixels(5)
                    ? null : "The insertion line remained after dropping the column.");
            RequireCleanExit(desktop);
        }

        private static void WindowAndAddress(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "address-root")).FullName;
            Directory.CreateDirectory(Path.Combine(folder, "media-data-project"));
            Directory.CreateDirectory(Path.Combine(folder, "noise"));
            string second = Directory.CreateDirectory(Path.Combine(artifacts, "second-window")).FullName;
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("address-root");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            desktop.Click(window, client.Width - scale.Pixels(343), scale.Pixels(70));
            var editField = new Region(scale.Pixels(265), scale.Pixels(55), scale.Pixels(435), scale.Pixels(30));
            WaitForFrame(window, artifacts, "address-edit", frame =>
                editField.Count(frame, 0x44475a) >= scale.Pixels(80)
                    ? null : "The address editor did not select the current path.");
            desktop.TypeText(window, "mdp");
            var candidates = new Region(scale.Pixels(270), scale.Pixels(91), scale.Pixels(280), scale.Pixels(40));
            WaitForFrame(window, artifacts, "address-candidate", frame =>
                candidates.Count(frame, DraculaBorder) >= scale.Pixels(65)
                    && candidates.Count(frame, DraculaSurface) >= candidates.Area / 2
                    ? null : "Fuzzy path completion was not drawn.");
            desktop.Key(window, 0x28); // Down
            WaitForFrame(window, artifacts, "address-highlight", frame =>
                candidates.Count(frame, 0x44475a) >= scale.Pixels(250)
                    ? null : "Down did not highlight the fuzzy path completion.");
            desktop.Key(window, 0x0d); // Enter
            if (desktop.WaitForWindow("media-data-project") != window)
                throw new InvalidOperationException("The fuzzy candidate opened in the wrong window.");
            desktop.NavigationButton(window, scale.Pixels(320), scale.Pixels(250), forward: false);
            desktop.WaitForWindow("address-root");
            desktop.NavigationButton(window, scale.Pixels(320), scale.Pixels(250), forward: true);
            desktop.WaitForWindow("media-data-project");

            desktop.LaunchAnother(second);
            IntPtr forwarded = desktop.WaitForWindow("second-window");
            if (forwarded == window || desktop.ExplorerWindows().Count != 2)
                throw new InvalidOperationException($"The extra execution did not open a new window in the original process ({desktop.ExplorerWindows().Count} Explorer windows).");
            var forwardedClient = desktop.Client(forwarded);
            var forwardedScale = new Scale(forwardedClient.Dpi);
            desktop.Click(forwarded, forwardedClient.Width - forwardedScale.Pixels(40), forwardedScale.Pixels(29));
            WaitForState(() => desktop.ExplorerWindows().Count == 1 && desktop.FindWindow("second-window") == forwarded,
                "Merging windows did not keep the active destination.");
            desktop.Click(forwarded, forwardedScale.Pixels(190), forwardedScale.Pixels(29));
            if (desktop.WaitForWindow("media-data-project") != forwarded)
                throw new InvalidOperationException("The merged tab was not retained.");

            int tabY = forwardedScale.Pixels(29);
            desktop.Drag(forwarded, forwardedScale.Pixels(190), tabY, forwardedScale.Pixels(30), tabY);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf tab_reorder "),
                "Dragging the second tab before the first did not reorder them.");
            desktop.Click(forwarded, forwardedScale.Pixels(250), tabY);
            desktop.WaitForWindow("second-window");
            desktop.Click(forwarded, forwardedScale.Pixels(50), tabY);
            if (desktop.WaitForWindow("media-data-project") != forwarded)
                throw new InvalidOperationException("Dragging a tab before the first tab did not reorder it.");

            desktop.Drag(forwarded, forwardedScale.Pixels(55), tabY, forwardedScale.Pixels(55), forwardedScale.Pixels(-75));
            try
            {
                WaitForState(() => desktop.ExplorerWindows().Count == 2 && desktop.FindWindow("second-window") == forwarded,
                    "Dropping a tab outside the window did not tear it off.");
            }
            catch (InvalidOperationException failure)
            {
                throw new InvalidOperationException(failure.Message + " Actual windows: " +
                    string.Join(", ", desktop.ExplorerWindows().Select(desktop.Title)), failure);
            }
            IntPtr detached = desktop.WaitForWindow("media-data-project");
            desktop.OffsetWindow(detached, forwardedScale.Pixels(250), 0);
            var detachedScale = new Scale(desktop.Client(detached).Dpi);
            desktop.DragBetweenWindows(detached, detachedScale.Pixels(55), detachedScale.Pixels(29),
                forwarded, forwardedScale.Pixels(32), tabY);
            WaitForState(() => desktop.ExplorerWindows().Count == 1 && desktop.FindWindow("media-data-project") == forwarded,
                "Dropping a tab on another tab bar did not transfer it and close its empty window.");

            for (int index = 0; index < 15; index++)
            {
                desktop.Click(forwarded, forwardedClient.Width - forwardedScale.Pixels(126), tabY);
                Thread.Sleep(50);
            }
            string overflow = Directory.CreateDirectory(Path.Combine(artifacts, "overflow-window")).FullName;
            desktop.LaunchAnother(overflow);
            desktop.WaitForWindow("overflow-window");
            desktop.Click(forwarded, forwardedClient.Width - forwardedScale.Pixels(40), tabY);
            WaitForState(() => desktop.ExplorerWindows().Count == 1
                && Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf merge_tabs [\d.]+ 18(?:\r?\n|$)"),
                "Merging did not retain all 18 tabs beyond the previous limit.");
            RequireCleanExit(desktop);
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
