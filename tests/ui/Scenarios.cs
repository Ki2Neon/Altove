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
        private const int TabRowHeight = 45;
        private const int TabCenterY = 26;
        private const int CaptionButtonWidth = 46;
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
                case "TitleBar":
                    TitleBar(executable, artifactDirectory);
                    break;
                case "QuickAccess":
                    QuickAccess(executable, artifactDirectory);
                    break;
                case "WindowDrag":
                    WindowDrag(executable, artifactDirectory);
                    break;
                case "FolderSizes":
                    FolderSizes(executable, artifactDirectory);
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

        private static void QuickAccess(string executable, string artifacts)
        {
            const string pinnedName = "pinned-folder";
            string pinned = Directory.CreateDirectory(Path.Combine(artifacts, pinnedName)).FullName;
            string pin = string.Join(",", Array.ConvertAll(pinned.ToCharArray(), character => (int)character));
            string settings = "{\"version\":1,\"theme\":\"dracula\",\"pins\":[[" + pin + "]]}";
            using var desktop = new PrivateDesktop(executable, null, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var scale = new Scale(desktop.Client(window).Dpi);
            int sidebarX = scale.Pixels(54);
            int homeY = scale.Pixels(159);
            int pcY = scale.Pixels(195);
            var pcRow = new Region(scale.Pixels(20), pcY - scale.Pixels(12), scale.Pixels(96), scale.Pixels(24));
            WaitForFrame(window, artifacts, "quick-access-before", frame =>
                pcRow.Count(frame, DraculaInk, 24) > 6 ? null : "The PC navigation row was not ready.");

            desktop.Click(window, sidebarX, pcY, right: true);
            var pcMenu = new Region(sidebarX, pcY, scale.Pixels(208), scale.Pixels(61));
            WaitForFrame(window, artifacts, "sidebar-pc-menu", frame =>
                pcMenu.Count(frame, DraculaSurface) > pcMenu.Area * 3 / 4
                    ? null : "Right-click did not open the PC menu.");
            desktop.Click(window, sidebarX + scale.Pixels(48), pcY + scale.Pixels(44));
            desktop.WaitForWindow("PC");
            desktop.Click(window, sidebarX, homeY);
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
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath), "\"pins\"\\s*:\\s*\\[\\s*\\]"),
                "The pinned folder was not removed from Home.");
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
            RequireHit(desktop, window, scale.Pixels(180), y, WindowHit.Client);
            RequireHit(desktop, window, dragX, y, WindowHit.Caption);
            RequireHit(desktop, window, dragX, scale.Pixels(1), WindowHit.Top);
            RequireHit(desktop, window, minimizeX, y, WindowHit.Minimize);
            RequireHit(desktop, window, maximizeX, y, WindowHit.Maximize);
            RequireHit(desktop, window, closeX, y, WindowHit.Close);

            desktop.Click(window, scale.Pixels(180), y);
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

            const int CompactTabStride = 146;
            const int TabLimit = 16;
            int cappedNewTabX = client.Width - scale.Pixels(210);
            for (int tabCount = 1; tabCount < TabLimit; tabCount++)
            {
                int newTabX = Math.Min(scale.Pixels(180 + (tabCount - 1) * CompactTabStride),
                    cappedNewTabX);
                int previousListings = Regex.Matches(desktop.ReadStandardError(), ListingStart).Count;
                desktop.Click(window, newTabX, y);
                WaitForState(() => Regex.Matches(desktop.ReadStandardError(), ListingStart).Count > previousListings,
                    $"The new-tab button stopped working after {tabCount} tabs.");
            }
            var trailingTab = new Region(client.Width - scale.Pixels(360), scale.Pixels(7),
                scale.Pixels(100), scale.Pixels(5));
            var newTabControl = new Region(cappedNewTabX - scale.Pixels(30), scale.Pixels(15),
                scale.Pixels(50), scale.Pixels(22));
            VisualFrame overflowed = WaitForFrame(window, artifacts, "tab-limit", frame =>
            {
                if (trailingTab.Count(frame, DraculaAccent, 12) < scale.Pixels(60))
                    return "The active tab did not scroll into view.";
                if (newTabControl.Count(frame, DraculaMuted, 24) < 10
                    || newTabControl.Count(frame, DraculaInk, 24) >= 5)
                    return "The new-tab button did not render as disabled at the tab limit.";
                return null;
            });
            int listingsAtLimit = Regex.Matches(desktop.ReadStandardError(), ListingStart).Count;
            desktop.Click(window, cappedNewTabX, y);
            desktop.Wheel(window, scale.Pixels(40), y, -120 * 16, horizontal: true);
            WaitForFrame(window, artifacts, "tab-overflow-scrolled", frame =>
                frame.CountDifferent(overflowed, scale.Pixels(52), scale.Pixels(8),
                    scale.Pixels(220), scale.Pixels(35), 5) > 100
                    ? null : "The overflowing tab strip did not scroll horizontally.");
            if (Regex.Matches(desktop.ReadStandardError(), ListingStart).Count != listingsAtLimit)
                throw new InvalidOperationException("Clicking the disabled button opened another tab.");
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
