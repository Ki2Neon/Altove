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
        private const int DraculaHover = 0x343746;
        private const int DraculaSelected = 0x44475a;
        private const int DarkAccent = 0x79d4d1;
        private const int GitHubLightSurface = 0xffffff;
        private const int GitHubLightPanel = 0xf6f8fa;
        private const int GitHubLightAccent = 0x075ebf;
        private const int Escape = 0x1b;
        private const int TabRowHeight = 45;
        private const int TabCenterY = 26;
        private const int CaptionButtonWidth = 46;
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
                case "TitleBar":
                    TitleBar(executable, artifactDirectory);
                    break;
                case "QuickAccessMenu":
                    QuickAccessMenu(executable, artifactDirectory);
                    break;
                case "WindowDrag":
                    WindowDrag(executable, artifactDirectory);
                    break;
                case "FolderSizes":
                    FolderSizes(executable, artifactDirectory);
                    break;
                case "ItemDisplayModes":
                    ItemDisplayModes(executable, artifactDirectory);
                    break;
                default:
                    throw new ArgumentException("Unknown UI scenario: " + name, nameof(name));
            }
        }

        private static void ItemDisplayModes(string executable, string artifacts)
        {
            using var desktop = new PrivateDesktop(executable, null, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int bodyTop = scale.Pixels(TabRowHeight);
            int bodyHeight = client.Height - bodyTop;
            int dialogWidth = Math.Min(scale.Pixels(840), client.Width - scale.Pixels(32));
            int dialogRight = (client.Width + dialogWidth) / 2;
            int dialogTop = bodyTop + Math.Max(scale.Pixels(16), (bodyHeight - scale.Pixels(650)) / 2);
            int iconX = dialogRight - scale.Pixels(202);
            int textX = dialogRight - scale.Pixels(127);
            int hiddenX = dialogRight - scale.Pixels(53);
            int pitch = scale.Pixels(30);
            int firstY = -1;
            var selectedColumn = new Region(dialogRight - scale.Pixels(362),
                dialogTop + scale.Pixels(124), scale.Pixels(92), scale.Pixels(122));

            desktop.Click(window, client.Width - scale.Pixels(30), scale.Pixels(108));
            var header = new Region(dialogRight - dialogWidth + scale.Pixels(12),
                dialogTop + scale.Pixels(7), scale.Pixels(90), scale.Pixels(36));
            WaitForFrame(window, artifacts, "item-display-settings", frame =>
                header.Count(frame, DraculaPanel) > header.Area / 3
                    ? null : "The settings header did not render.");
            desktop.TypeText(window, "ツールバー");

            Region Cell(int x, int y) =>
                new Region(x - scale.Pixels(17), y - scale.Pixels(6), scale.Pixels(34), scale.Pixels(12));
            bool Selected(VisualFrame frame, int x, int y)
            {
                var region = Cell(x, y);
                return region.Count(frame, DraculaSelected) > region.Area / 3;
            }
            bool HasMode(string text, string key, string mode) =>
                Regex.IsMatch(text, "\"" + Regex.Escape("toolbar:" + key) + "\"\\s*:\\s*\"" + mode + "\"");

            WaitForFrame(window, artifacts, "item-display-before", frame =>
            {
                int top = selectedColumn.FindFirstRow(frame, DraculaSelected);
                if (top < 0)
                    return "Toolbar item display choices did not render.";
                firstY = top + scale.Pixels(12);
                int bothX = dialogRight - scale.Pixels(314);
                return Enumerable.Range(0, 5).All(row => Selected(frame, bothX, firstY + row * pitch))
                    ? null : "The first five toolbar rows did not show their default display method.";
            });

            desktop.Drag(window, iconX, firstY, textX, firstY + 2 * pitch, () =>
                WaitForFrame(window, artifacts, "item-display-during-drag", frame =>
                    Enumerable.Range(0, 3).All(row => Selected(frame, iconX, firstY + row * pitch))
                        ? null : "The drag did not keep using its starting display method."));
            WaitForState(() =>
            {
                string text = ReadShared(desktop.PreferencesPath);
                return HasMode(text, "back", "icon_only") && HasMode(text, "forward", "icon_only")
                    && HasMode(text, "parent", "icon_only");
            }, "Dragging did not persist the first three icon-only settings.");

            int refreshY = firstY + 3 * pitch;
            int chooseFolderY = firstY + 4 * pitch;
            desktop.MovePointer(window, hiddenX, chooseFolderY);
            var releasedCell = Cell(hiddenX, chooseFolderY);
            WaitForFrame(window, artifacts, "item-display-released", frame =>
                releasedCell.Count(frame, DraculaHover) > releasedCell.Area / 3
                    ? null : "Moving after release still applied the display method.");

            desktop.Click(window, textX, refreshY);
            WaitForState(() => HasMode(ReadShared(desktop.PreferencesPath), "refresh", "text_only"),
                "The plain click did not persist the anchor row's setting.");
            desktop.ShiftClick(window, hiddenX, firstY);
            WaitForState(() =>
            {
                string text = ReadShared(desktop.PreferencesPath);
                return new[] { "back", "forward", "parent", "refresh" }
                    .All(key => HasMode(text, key, "hidden")) && !text.Contains("\"toolbar:choose-folder\"");
            }, "Shift-click did not persist the reverse inclusive range with its selected method.");
            WaitForFrame(window, artifacts, "item-display-shift-range", frame =>
                Enumerable.Range(0, 4).All(row => Selected(frame, hiddenX, firstY + row * pitch))
                    ? null : "The selected Shift range did not repaint.");

            desktop.ShiftClick(window, textX, firstY + pitch);
            WaitForState(() =>
            {
                string text = ReadShared(desktop.PreferencesPath);
                return HasMode(text, "back", "hidden")
                    && new[] { "forward", "parent", "refresh" }.All(key => HasMode(text, key, "text_only"))
                    && !text.Contains("\"toolbar:choose-folder\"");
            }, "A second Shift-click changed the anchor or applied the method outside its range.");
            RequireCleanExit(desktop);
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
            var forwardedScale = new Scale(desktop.Client(forwarded).Dpi);
            int mergeX = TitleActionX(desktop, forwarded, fromRight: 0);
            int newTabX = TitleActionX(desktop, forwarded, fromRight: 1);
            desktop.Click(forwarded, mergeX, forwardedScale.Pixels(29));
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
                desktop.Click(forwarded, newTabX, tabY);
                Thread.Sleep(50);
            }
            string overflow = Directory.CreateDirectory(Path.Combine(artifacts, "overflow-window")).FullName;
            desktop.LaunchAnother(overflow);
            desktop.WaitForWindow("overflow-window");
            desktop.Click(forwarded, mergeX, tabY);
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

        private static void FolderSizes(string executable, string artifacts)
        {
            const string folderName = "folder-sizes";
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, folderName)).FullName;
            string empty = Directory.CreateDirectory(Path.Combine(folder, "empty", "child")).FullName;
            string nested = Directory.CreateDirectory(Path.Combine(folder, "nested", "child")).FullName;
            File.WriteAllBytes(Path.Combine(nested, "fixture.bin"), new byte[1536]);

            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow(folderName);
            var scale = new Scale(desktop.Client(window).Dpi);
            // Default Details has the size column after Name, Modified and Type, with two 31-DIP rows.
            var emptySize = new Region(scale.Pixels(682), scale.Pixels(170), scale.Pixels(76), scale.Pixels(20));
            var nestedSize = new Region(scale.Pixels(682), scale.Pixels(201), scale.Pixels(76), scale.Pixels(20));
            VisualFrame initial = WaitForFrame(window, artifacts, "folder-sizes", frame =>
            {
                if (emptySize.Count(frame, DraculaMuted, 24) < 6)
                    return "The empty directory did not render a size.";
                if (nestedSize.Count(frame, DraculaMuted, 24) < 6)
                    return "The directory containing a nested file did not render a size.";
                return null;
            });

            VisualFrame WaitForSizeChange(string name, VisualFrame previous, string error) =>
                WaitForFrame(window, artifacts, name, frame =>
                    nestedSize.Count(frame, DraculaMuted, 24) >= 6
                    && nestedSize.CountDifferent(frame, previous, 12) > 8 ? null : error);

            string changed = Path.Combine(nested, "changed.bin");
            File.WriteAllBytes(changed, new byte[1536]);
            VisualFrame added = WaitForSizeChange("folder-size-added", initial,
                "Adding a nested file did not update the visible folder size.");

            using (var file = new FileStream(changed, FileMode.Open, FileAccess.Write))
                file.SetLength(7168);
            WaitForSizeChange("folder-size-written", added,
                "Resizing a nested file did not update the visible folder size.");

            string moved = Path.Combine(empty, "changed.bin");
            File.Move(changed, moved);
            WaitForFrame(window, artifacts, "folder-size-moved", frame =>
                emptySize.CountDifferent(frame, initial, 12) > 8 && nestedSize.CountDifferent(frame, initial, 12) <= 4
                    ? null : "Moving a nested file did not update the sizes of both directories.");

            File.Delete(moved);
            WaitForFrame(window, artifacts, "folder-size-deleted", frame =>
                emptySize.CountDifferent(frame, initial, 12) <= 4 && nestedSize.CountDifferent(frame, initial, 12) <= 4
                    ? null : "Deleting the nested file did not restore the original folder size.");
            RequireCleanExit(desktop);
        }

        private static void QuickAccessMenu(string executable, string artifacts)
        {
            const string pinnedName = "pinned-folder";
            string pinned = Directory.CreateDirectory(Path.Combine(artifacts, pinnedName)).FullName;
            string pin = string.Join(",", Array.ConvertAll(pinned.ToCharArray(), character => (int)character));
            string settings = WorkspaceSettings.Remove(WorkspaceSettings.Length - 1)
                + ",\"quick_access\":{\"entries\":[{\"id\":8,\"kind\":\"folder\",\"path\":[" + pin
                + "]}],\"next_id\":9}}";
            using var desktop = new PrivateDesktop(executable, null, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var scale = new Scale(desktop.Client(window).Dpi);
            int sidebarX = scale.Pixels(54);
            int pcY = scale.Pixels(195);
            var pcRow = new Region(scale.Pixels(20), pcY - scale.Pixels(12), scale.Pixels(96), scale.Pixels(24));
            WaitForFrame(window, artifacts, "quick-access-before", frame =>
                pcRow.Count(frame, DraculaInk, 24) > 6 ? null : "The PC navigation row was not ready.");

            desktop.Click(window, sidebarX, pcY, right: true);
            var pcMenu = new Region(sidebarX, pcY, scale.Pixels(208), scale.Pixels(61));
            WaitForFrame(window, artifacts, "sidebar-pc-menu", frame =>
                pcMenu.Count(frame, DraculaSurface) > pcMenu.Area * 3 / 4
                    ? null : "Right-click did not open the PC menu.");
            int actionX = sidebarX + scale.Pixels(48);
            int actionY = pcY + scale.Pixels(44);
            var hoveredAction = new Region(actionX - scale.Pixels(16), actionY - scale.Pixels(8),
                scale.Pixels(32), scale.Pixels(16));
            desktop.MovePointer(window, actionX, actionY);
            WaitForFrame(window, artifacts, "sidebar-pc-menu-hover", frame =>
                hoveredAction.Count(frame, DraculaHover) > hoveredAction.Area / 2
                    ? null : "The new-tab action did not receive a pointer hover.");
            desktop.Click(window, actionX, actionY);
            var secondTab = new Region(scale.Pixels(164), scale.Pixels(7), scale.Pixels(70), scale.Pixels(5));
            WaitForFrame(window, artifacts, "sidebar-pc-new-tab", frame =>
                secondTab.Count(frame, DraculaAccent, 12) >= scale.Pixels(40)
                    ? null : "Clicking the PC menu did not select a newly opened tab.");
            desktop.WaitForWindow("PC");
            desktop.Click(window, scale.Pixels(55), scale.Pixels(TabCenterY));
            desktop.WaitForWindow("ホーム");

            int pinnedX = scale.Pixels(262);
            int pinnedY = scale.Pixels(181);
            var pinnedRow = new Region(scale.Pixels(232), pinnedY - scale.Pixels(9), scale.Pixels(125), scale.Pixels(18));
            WaitForFrame(window, artifacts, "home-pin", frame =>
                pinnedRow.Count(frame, DraculaInk, 24) > 16 ? null : "The pinned folder was not displayed in Home.");
            desktop.Click(window, pinnedX, pinnedY, right: true);
            var pinMenu = new Region(pinnedX, pinnedY, scale.Pixels(208), scale.Pixels(220));
            WaitForFrame(window, artifacts, "home-pin-menu", frame =>
                pinMenu.Count(frame, DraculaBorder) > 80 ? null : "Right-click did not open the pinned folder menu.");
            desktop.Click(window, pinnedX + scale.Pixels(48), pinnedY + scale.Pixels(122));
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"quick_access\"\\s*:\\s*\\{\\s*\"entries\"\\s*:\\s*\\[\\s*\\]"),
                "The saved quick access still contained the removed folder.");
            if (!Directory.Exists(pinned))
                throw new InvalidOperationException("Unpinning removed the folder from disk.");
            RequireCleanExit(desktop);
        }

        private static void ThemeGroups(string executable, string artifacts)
        {
            using var desktop = new PrivateDesktop(executable, null, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int bodyTop = scale.Pixels(TabRowHeight);
            int bodyHeight = client.Height - bodyTop;
            int dialogLeft = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int dialogTop = bodyTop + Math.Max(scale.Pixels(16), (bodyHeight - scale.Pixels(650)) / 2);
            int dialogWidth = Math.Min(scale.Pixels(840), client.Width - 2 * dialogLeft);
            int dialogHeight = Math.Min(scale.Pixels(650), bodyHeight - 2 * (dialogTop - bodyTop));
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

            RequireHit(desktop, window, client.Width - scale.Pixels(CaptionButtonWidth / 2),
                scale.Pixels(TabCenterY), WindowHit.Close);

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

        private static void TitleBar(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "a")).FullName;
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("a");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int y = scale.Pixels(TabCenterY);
            int minimizeX = client.Width - scale.Pixels(CaptionButtonWidth * 5 / 2);
            int maximizeX = client.Width - scale.Pixels(CaptionButtonWidth * 3 / 2);
            int closeX = client.Width - scale.Pixels(CaptionButtonWidth / 2);
            int dragX = client.Width - scale.Pixels(CaptionButtonWidth * 3 + 24);
            var firstTab = new Region(scale.Pixels(24), scale.Pixels(7), scale.Pixels(100), scale.Pixels(5));
            var secondTab = new Region(scale.Pixels(170), scale.Pixels(7), scale.Pixels(100), scale.Pixels(5));
            const string ListingStart = "altove_perf browse_sorted ";

            WaitForState(() => desktop.ReadStandardError().Contains(ListingStart),
                "Fixture folder listing was not ready.");
            if (desktop.TopFrameHeight(window) > scale.Pixels(8))
                throw new InvalidOperationException("A separate native title bar remains above the client area.");
            WaitForFrame(window, artifacts, "integrated-tab-row", frame =>
            {
                if (firstTab.Count(frame, DraculaAccent, 12) < scale.Pixels(60))
                    return "The first tab did not render at the top of the client area.";
                foreach (int x in new[] { minimizeX, maximizeX, closeX })
                {
                    var glyph = new Region(x - scale.Pixels(8), y - scale.Pixels(8),
                        scale.Pixels(16), scale.Pixels(16));
                    if (glyph.Count(frame, DraculaInk, 24) + glyph.Count(frame, DraculaMuted, 24) < 4)
                        return "A window control did not render on the tab row.";
                }
                return null;
            });

            RequireHit(desktop, window, scale.Pixels(60), y, WindowHit.Client);
            int newTabX = TitleActionX(desktop, window, fromRight: 1);
            RequireHit(desktop, window, newTabX, y, WindowHit.Client);
            RequireHit(desktop, window, TitleActionX(desktop, window, fromRight: 0), y, WindowHit.Client);
            RequireHit(desktop, window, dragX, y, WindowHit.Caption);
            RequireHit(desktop, window, dragX, scale.Pixels(1), WindowHit.Top);
            RequireHit(desktop, window, minimizeX, y, WindowHit.Minimize);
            RequireHit(desktop, window, maximizeX, y, WindowHit.Maximize);
            RequireHit(desktop, window, closeX, y, WindowHit.Close);

            desktop.Click(window, newTabX, y);
            WaitForFrame(window, artifacts, "second-tab", frame =>
                secondTab.Count(frame, DraculaAccent, 12) >= scale.Pixels(60)
                    ? null : "Clicking the new-tab button did not create and select a tab.");
            desktop.Click(window, scale.Pixels(60), y);
            WaitForFrame(window, artifacts, "first-tab-selected", frame =>
                firstTab.Count(frame, DraculaAccent, 12) >= scale.Pixels(60)
                    ? null : "Clicking the first tab did not select it.");
            desktop.Click(window, scale.Pixels(280), y);
            WaitForFrame(window, artifacts, "second-tab-closed", frame =>
                secondTab.Count(frame, DraculaPanel, 4) < secondTab.Area / 3
                    ? null : "Clicking the second tab close button did not close the tab.");

            for (int tabCount = 1; tabCount < 18; tabCount++)
            {
                int previousListings = Regex.Matches(desktop.ReadStandardError(), ListingStart).Count;
                desktop.Click(window, newTabX, y);
                WaitForState(() => Regex.Matches(desktop.ReadStandardError(), ListingStart).Count > previousListings,
                    $"The new-tab button stopped working after {tabCount} tabs.");
            }
            var trailingTab = new Region(newTabX - scale.Pixels(134), scale.Pixels(7),
                scale.Pixels(90), scale.Pixels(5));
            VisualFrame overflowed = WaitForFrame(window, artifacts, "tabs-overflowed", frame =>
                trailingTab.Count(frame, DraculaAccent, 12) >= scale.Pixels(40)
                    ? null : "The active tab did not scroll into view.");
            desktop.Wheel(window, scale.Pixels(40), y, -120 * 16, horizontal: true);
            WaitForFrame(window, artifacts, "tab-overflow-scrolled", frame =>
                frame.CountDifferent(overflowed, scale.Pixels(52), scale.Pixels(8),
                    scale.Pixels(220), scale.Pixels(35), 5) > 100
                    ? null : "The overflowing tab strip did not scroll horizontally.");
            RequireHit(desktop, window, dragX, y, WindowHit.Caption);
            RequireHit(desktop, window, maximizeX, y, WindowHit.Maximize);

            desktop.ClickNonClient(window, dragX, y, WindowHit.Caption, doubleClick: true);
            WaitForState(() => desktop.IsMaximized(window), "Double-clicking the caption did not maximize the window.");
            int maximizedButtonX = desktop.Client(window).Width - scale.Pixels(CaptionButtonWidth * 3 / 2);
            WaitForState(() => desktop.HitTest(window, maximizedButtonX, y) == WindowHit.Maximize,
                "The maximize button did not move to the right edge after maximizing.");
            desktop.ClickNonClient(window, maximizedButtonX, y, WindowHit.Maximize);
            WaitForState(() => !desktop.IsMaximized(window)
                && desktop.HitTest(window, maximizeX, y) == WindowHit.Maximize,
                "The maximize button did not restore the window and its controls.");
            desktop.ClickNonClient(window, maximizeX, y, WindowHit.Maximize);
            WaitForState(() => desktop.IsMaximized(window), "The maximize button did not maximize the window.");
            desktop.Restore(window);
            WaitForState(() => !desktop.IsMaximized(window), "Windows did not restore the window from maximize.");
            desktop.ClickNonClient(window, minimizeX, y, WindowHit.Minimize);
            WaitForState(() => desktop.IsMinimized(window), "The minimize button did not minimize the window.");
            desktop.Restore(window);
            WaitForState(() => !desktop.IsMinimized(window), "Windows did not restore the minimized window.");
            desktop.ClickNonClient(window, closeX, y, WindowHit.Close);
            WaitForState(() => desktop.FindWindow() == IntPtr.Zero, "The close button did not close the window.");
            RequireCleanExit(desktop);
        }

        private static void WindowDrag(string executable, string artifacts)
        {
            foreach (bool enabled in new[] { false, true })
            {
                string caseDirectory = Path.Combine(artifacts, enabled ? "drag-enabled" : "drag-default");
                string folder = Directory.CreateDirectory(Path.Combine(caseDirectory, "empty-folder")).FullName;
                string settings = enabled ? DraculaSettings.Insert(1, "\"right_drag_window\":true,") : DraculaSettings;
                using var desktop = new PrivateDesktop(executable, folder, caseDirectory, settings);
                IntPtr window = desktop.WaitForWindow("empty-folder");
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                int x = scale.Pixels(320);
                int y = scale.Pixels(220);
                int dx = scale.Pixels(76);
                int dy = scale.Pixels(52);
                var popup = new Region(x, y, scale.Pixels(208), scale.Pixels(200));

                WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                    "Fixture folder listing was not ready.");
                VisualFrame before = WaitForFrame(window, caseDirectory, "before",
                    frame => popup.Count(frame, DraculaSurface) > popup.Area / 2
                        ? null : "The empty file pane did not render.");
                WindowBounds start = desktop.Bounds(window);
                desktop.DragRight(window, x, y, dx, dy);
                WindowBounds expected = enabled ? start with { X = start.X + dx, Y = start.Y + dy } : start;
                WindowBounds actual = desktop.Bounds(window);
                if (actual != expected)
                    throw new InvalidOperationException($"Right-drag (enabled={enabled}) moved to {actual}, expected {expected}.");

                if (enabled)
                {
                    int titleY = scale.Pixels(TabCenterY);
                    RequireHit(desktop, window, scale.Pixels(60), titleY, WindowHit.Client, primeMouse: false);
                    RequireHit(desktop, window, scale.Pixels(6), titleY, WindowHit.Caption, primeMouse: false);
                    RequireHit(desktop, window, client.Width - scale.Pixels(162), titleY,
                        WindowHit.Caption, primeMouse: false);
                    RequireHit(desktop, window, client.Width - scale.Pixels(CaptionButtonWidth / 2), titleY,
                        WindowHit.Close, primeMouse: false);
                    WaitForFrame(window, caseDirectory, "right-drag-moved", frame =>
                        popup.Count(frame, DraculaBorder) <= popup.Count(before, DraculaBorder) + 10
                            ? null : "The right-drag also opened a context menu.");

                    desktop.Click(window, x, y, right: true);
                    WaitForFrame(window, caseDirectory, "short-right-click", frame =>
                        popup.Count(frame, DraculaBorder) > popup.Count(before, DraculaBorder) + 40
                            ? null : "The short right-click did not open the file pane menu.");
                    if (desktop.Bounds(window) != expected)
                        throw new InvalidOperationException("The short right-click moved the window.");

                    desktop.Key(window, Escape);
                    desktop.ClickNonClient(window, client.Width - scale.Pixels(CaptionButtonWidth * 3 / 2),
                        titleY, WindowHit.Maximize);
                    WaitForState(() => desktop.IsMaximized(window), "The window did not maximize for the drag check.");
                    desktop.DragRight(window, x, y, dx, dy);
                    WaitForState(() => !desktop.IsMaximized(window), "Right-dragging did not restore the maximized window.");
                }

                RequireCleanExit(desktop);
            }
        }

        private static void RequireHit(PrivateDesktop desktop, IntPtr window, int x, int y, WindowHit expected,
            bool primeMouse = true)
        {
            WindowHit actual = desktop.HitTest(window, x, y, primeMouse);
            if (actual != expected)
                throw new InvalidOperationException($"Expected {expected} at ({x}, {y}), got {actual}.");
        }

        // Find Merge then New Tab while walking left from the caption buttons.
        private static int TitleActionX(PrivateDesktop desktop, IntPtr window, int fromRight)
        {
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int y = scale.Pixels(TabCenterY);
            int start = -1;
            for (int x = client.Width - scale.Pixels(CaptionButtonWidth * 3); x >= 0; x--)
            {
                if (desktop.HitTest(window, x, y, primeMouse: false) == WindowHit.Client)
                {
                    if (start < 0)
                        start = x;
                }
                else if (start >= 0)
                {
                    if (fromRight-- == 0)
                        return (x + 1 + start) / 2;
                    start = -1;
                }
            }
            throw new InvalidOperationException("The new-tab and merge controls were not found in the title row.");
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

            public int CountDifferent(VisualFrame image, VisualFrame other, int tolerance) =>
                image.CountDifferent(other, x, y, width, height, tolerance);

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
