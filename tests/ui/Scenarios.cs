#nullable enable

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading;

namespace Altove.UiTests
{
    public static partial class Scenarios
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
        private const int AddressEditButtonFromRight = 326;
        private const string DraculaSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"altove\",\"sidebar\":false}";
        private const string NativeSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"windows_classic\",\"sidebar\":false}";
        private const string ThemedWindowsSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"context_menu\":\"altove_windows\",\"sidebar\":false}";
        private const string WorkspaceSettings =
            "{\"version\":1,\"theme\":\"dracula\",\"sidebar\":true,\"details\":false}";

        public static void Run(string name, string executable, string artifactDirectory,
            string? searchProfile = null, int searchDiskIndexGiB = 0)
        {
            switch (name)
            {
                case "ContextMenu":
                    ContextMenu(executable, artifactDirectory);
                    break;
                case "ContextMenuLayout":
                    ContextMenuLayout(executable, artifactDirectory);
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
                case "MenuTiming":
                    MenuTiming(executable, artifactDirectory);
                    break;
                case "MenuCascade":
                    MenuCascade(executable, artifactDirectory);
                    break;
                case "MenuKeyboard":
                    MenuKeyboard(executable, artifactDirectory);
                    break;
                case "MenuEditing":
                    MenuEditing(executable, artifactDirectory);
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
                case "StartupSelection":
                    StartupSelection(executable, artifactDirectory);
                    break;
                case "TitleBar":
                    TitleBar(executable, artifactDirectory);
                    break;
                case "QuickAccessMenu":
                    QuickAccessMenu(executable, artifactDirectory);
                    break;
                case "QuickAccessPins":
                    QuickAccessPins(executable, artifactDirectory);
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
                case "JapaneseInput":
                    JapaneseInput(executable, artifactDirectory);
                    break;
                case "ExplorerMouse":
                    ExplorerMouse(executable, artifactDirectory);
                    break;
                case "MarqueeSelection":
                    MarqueeSelection(executable, artifactDirectory);
                    break;
                case "OutboundFileDrag":
                    OutboundFileDrag(executable, artifactDirectory);
                    break;
                case "DescendantAddress":
                    DescendantAddress(executable, artifactDirectory);
                    break;
                case "PaneToolbar":
                    PaneToolbar(executable, artifactDirectory);
                    break;
                case "ToolbarDropdown":
                    ToolbarDropdown(executable, artifactDirectory);
                    break;
                case "AddressClickMode":
                    AddressClickMode(executable, artifactDirectory);
                    break;
                case "AppIcon":
                    AppIcon(executable, artifactDirectory);
                    break;
                case "LoadingProgress":
                    LoadingProgress(executable, artifactDirectory);
                    break;
                case "IconLabels":
                    IconLabels(executable, artifactDirectory);
                    break;
                case "BlankClick":
                    BlankClick(executable, artifactDirectory);
                    break;
                case "SettingsFolderPicker":
                    SettingsFolderPicker(executable, artifactDirectory);
                    break;
                case "KeyboardShortcuts":
                    KeyboardShortcuts(executable, artifactDirectory);
                    break;
                case "ActionHighlight":
                    ActionHighlight(executable, artifactDirectory);
                    break;
                case "NestedSearch":
                    NestedSearch(executable, artifactDirectory);
                    break;
                case "SearchHistory":
                    SearchHistory(executable, artifactDirectory);
                    break;
                case "SearchOptions":
                    SearchOptions(executable, artifactDirectory);
                    break;
                case "SearchTargets":
                    SearchTargets(executable, artifactDirectory);
                    break;
                case "SearchIndexMemory":
                    SearchIndexMemory(executable, artifactDirectory);
                    break;
                case "SearchBackend":
                    SearchBackend(executable, artifactDirectory);
                    break;
                case "CDriveSearchRender":
                    CDriveSearchRender(executable, artifactDirectory, searchProfile, searchDiskIndexGiB);
                    break;
                case "ParallelSearchRender":
                    ParallelSearchRender(executable, artifactDirectory, searchProfile, searchDiskIndexGiB);
                    break;
                case "DetailsColumns":
                    DetailsColumns(executable, artifactDirectory);
                    break;
                case "DetailsGrid":
                    DetailsGrid(executable, artifactDirectory);
                    break;
                case "ExplorerMigration":
                    ExplorerMigration(executable, artifactDirectory);
                    break;
                default:
                    throw new ArgumentException("Unknown UI scenario: " + name, nameof(name));
            }
        }

        private static void NestedSearch(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "nested-search")).FullName;
            string child = Directory.CreateDirectory(Path.Combine(root, "child", "deep")).FullName;
            File.WriteAllText(Path.Combine(child, "z match.txt"), "Nested search fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("nested-search");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            var rootNode = new Region(client.Width - scale.Pixels(31), scale.Pixels(63),
                scale.Pixels(6), scale.Pixels(6));
            var childNode = new Region(client.Width - scale.Pixels(22), scale.Pixels(72),
                scale.Pixels(6), scale.Pixels(6));
            var buttonPadding = new Region(client.Width - scale.Pixels(38), scale.Pixels(64),
                scale.Pixels(5), scale.Pixels(12));
            void ExpectToggle(string capture, int background)
            {
                desktop.MovePointer(owner, scale.Pixels(260), scale.Pixels(130));
                WaitForFrame(owner, artifacts, capture, frame =>
                    rootNode.Count(frame, DraculaInk, 50) >= 3 && childNode.Count(frame, DraculaInk, 50) >= 3
                    && buttonPadding.Count(frame, background, 8) > buttonPadding.Area / 2
                        ? null : "The nest toggle did not preserve its icon position and show the expected background.");
            }
            ExpectToggle("nested-search-off", DraculaPanel);

            int Results(int count) => Regex.Matches(desktop.ReadStandardError(), $@"altove_perf search_results [\d.]+ {count}\b").Count;
            int Listings() => Regex.Matches(desktop.ReadStandardError(), @"altove_perf browse_sorted ").Count;
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46); // Ctrl+F
            desktop.TypeText(owner, "z");
            WaitForState(() => Results(0) > 0, "The initial search included a descendant.");
            desktop.Click(owner, client.Width - scale.Pixels(24), scale.Pixels(70));
            WaitForState(() => Results(1) > 0, "Nested search did not find the descendant.");
            ExpectToggle("nested-search-on", DraculaSelected);
            int listings = Listings();
            File.WriteAllText(Path.Combine(root, "root-note.txt"), "Triggers a direct listing notification");
            File.WriteAllText(Path.Combine(child, "z after.txt"), "Changed while nested search was active");
            WaitForState(() => Results(2) > 0, "Nested search did not refresh for an external change.");
            if (Listings() != listings)
                throw new InvalidOperationException("A change notification reloaded the hidden folder listing.");
            int directSearches = Results(0);
            desktop.Click(owner, client.Width - scale.Pixels(24), scale.Pixels(70));
            WaitForState(() => Results(0) > directSearches && Listings() > listings,
                "Turning off nested search did not reload the listing and restore the original scope.");
            ExpectToggle("nested-search-off-again", DraculaPanel);
            RequireCleanExit(desktop);
        }

        private static void SearchHistory(string executable, string artifacts)
        {
            const int folderCount = 42;
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "search-history-root")).FullName;
            for (int i = 0; i < folderCount; i++)
                Directory.CreateDirectory(Path.Combine(root, $"z folder {i:00}"));
            string last = $"z folder {folderCount - 1:00}";
            Directory.CreateDirectory(Path.Combine(root, last, "explore-child"));
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("search-history-root");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            var names = new Region(scale.Pixels(36), scale.Pixels(160), scale.Pixels(72), client.Height - scale.Pixels(200));
            var search = new Region(client.Width - scale.Pixels(298), scale.Pixels(57), scale.Pixels(60), scale.Pixels(26));
            void Back() => desktop.NavigationButton(owner, scale.Pixels(320), scale.Pixels(250), forward: false);

            desktop.Chord(owner, ConsoleModifiers.Control, 0x46);
            desktop.TypeText(owner, "z");
            WaitForState(() => SearchResultCount(desktop, folderCount) > 0, "The history fixture did not find all matching folders.");
            desktop.Key(owner, 0x0d); // Commit the query and focus the result list.
            VisualFrame start = WaitForFrame(owner, artifacts, "search-first-results", frame =>
                names.Count(frame, DraculaInk, 30) > scale.Pixels(80) ? null : "The first search results did not render.");
            desktop.Key(owner, 0x23); // End selects the last result and scrolls to it.
            VisualFrame bottom = WaitForFrame(owner, artifacts, "search-position-before", frame =>
                names.Count(frame, DraculaSelected, 8) > scale.Pixels(100)
                && names.CountDifferent(start, frame, 14) > scale.Pixels(200)
                    ? null : "The selected search result was not scrolled into view.");
            desktop.Key(owner, 0x0d);
            desktop.WaitForWindow(last);
            desktop.Key(owner, 0x28);
            desktop.Key(owner, 0x0d);
            desktop.WaitForWindow("explore-child");

            Back();
            desktop.WaitForWindow(last);
            int searches = SearchResultCount(desktop, folderCount);
            desktop.Chord(owner, ConsoleModifiers.Alt, 0x25); // Alt+Left
            desktop.WaitForWindow("search-history-root");
            WaitForState(() => SearchResultCount(desktop, folderCount) > searches, "Back did not refresh the restored search.");
            desktop.MovePointer(owner, scale.Pixels(500), scale.Pixels(111));
            WaitForFrame(owner, artifacts, "search-position-restored", frame =>
                names.Count(frame, DraculaSelected, 8) > scale.Pixels(100)
                && names.CountDifferent(bottom, frame, 18) < scale.Pixels(220)
                && search.CountDifferent(bottom, frame, 18) < scale.Pixels(40)
                    ? null : "Back did not restore the query, selection, and scroll position.");
            desktop.NavigationButton(owner, scale.Pixels(320), scale.Pixels(250), forward: true);
            desktop.WaitForWindow(last);
            RequireCleanExit(desktop);
        }

        private static void SearchOptions(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "search-options")).FullName;
            foreach (string file in new[]
            {
                "cat.txt", "catalog.txt", "Cat-01.txt", "dog.txt",
                "報告 月次.txt", "月次 報告.txt", "報告 年次.txt", "月次報告.txt", "報告 月次集計.txt", "月次 集計.txt", "報告.txt",
            })
                File.WriteAllText(Path.Combine(root, file), "Search option fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("search-options");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            int Center(int offset) => client.Width - scale.Pixels(offset);
            int y = scale.Pixels(70);
            var status = new Region(scale.Pixels(12), client.Height - scale.Pixels(29), scale.Pixels(360), scale.Pixels(27));
            const int matchCase = 116;
            const int wholeWord = 86;
            const int regex = 56;
            bool On(VisualFrame frame, int offset)
            {
                var button = new Region(Center(offset) - scale.Pixels(10), y - scale.Pixels(8),
                    scale.Pixels(20), scale.Pixels(16));
                return button.Count(frame, DraculaSelected, 8) > button.Area / 2;
            }
            void Toggle(int offset, int results, string error)
            {
                int previous = SearchResultCount(desktop, results);
                desktop.Click(owner, Center(offset), y);
                WaitForState(() => SearchResultCount(desktop, results) > previous, error);
            }
            void Search(string value, int results, string error)
            {
                int previous = SearchResultCount(desktop, results);
                desktop.Chord(owner, ConsoleModifiers.Control, 'F');
                desktop.TypeText(owner, value);
                WaitForState(() => SearchResultCount(desktop, results) > previous, error);
            }

            Search("報告  月次", 4, "The name query did not require both substrings.");
            Search("月次\u3000報告", 4, "Substring terms did not support reversed order and an ideographic space.");
            Search("報告 月次 tx", 4, "The extension did not support partial matching.");
            Search("報告.txt", 3, "The filename and extension did not match together.");
            Search("月次集", 1, "A substring inside the filename was omitted.");

            Search("cat", 3, "The plain query did not include partial names and case variants.");
            Toggle(wholeWord, 2, "Whole-word search included a partial match or omitted a case variant.");
            Toggle(matchCase, 1, "Match case did not exclude the uppercase variant.");
            WaitForFrame(owner, artifacts, "search-whole-word-and-case", frame =>
                On(frame, wholeWord) && On(frame, matchCase) && !On(frame, regex)
                    ? null : "The two active search options did not use the selected backgrounds.");

            Toggle(wholeWord, 2, "Turning off whole-word search did not restore substring matching.");
            Toggle(regex, 2, "The regular expression switch did not run the search.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46);
            desktop.TypeText(owner, "[");
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf search_invalid_pattern "),
                "The invalid regular expression was not reported by the search worker.");
            WaitForFrame(owner, artifacts, "search-invalid-regex", frame =>
                On(frame, regex) && status.Count(frame, DraculaMuted, 30) > scale.Pixels(24)
                    ? null : "The invalid regular expression did not show an error in the status bar.");

            int matches = SearchResultCount(desktop, 1);
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46);
            desktop.TypeText(owner, "^cat\\.txt$");
            WaitForState(() => SearchResultCount(desktop, 1) > matches, "A valid anchored pattern did not recover from the syntax error.");
            RequireCleanExit(desktop);
        }

        private static void SearchTargets(string executable, string artifacts)
        {
            const string needle = "anchorqz31";
            const string marker = "markerqz55";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "search-targets")).FullName;
            string child = Directory.CreateDirectory(Path.Combine(root, marker, "inner")).FullName;
            File.WriteAllText(Path.Combine(child, "opaque.txt"), "Different text");
            File.WriteAllText(Path.Combine(root, "opaque.txt"), "Outside the marked directory");
            File.WriteAllText(Path.Combine(root, needle + ".txt"), "Different text");
            File.WriteAllText(Path.Combine(root, "text.txt"), "first\r\n" + needle);

            void Package(string name, params (string Part, string Xml)[] members)
            {
                using var stream = File.Create(Path.Combine(root, name));
                using var package = new ZipArchive(stream, ZipArchiveMode.Create);
                foreach (var (path, xml) in members)
                {
                    using var document = new StreamWriter(package.CreateEntry(path).Open());
                    document.Write(xml);
                }
            }
            Package("word.docx", ("word/document.xml",
                    "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">" +
                    $"<w:body><w:p><w:r><w:t>{needle[..5]}</w:t></w:r>" +
                    $"<w:r><w:t>{needle[5..]}</w:t></w:r></w:p></w:body></w:document>"));
            const string documentRelationships = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
            const string packageRelationships = "http://schemas.openxmlformats.org/package/2006/relationships";
            const string spreadsheet = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
            Package("spreadsheet.xlsx",
                ("_rels/.rels", $"<Relationships xmlns=\"{packageRelationships}\">" +
                    $"<Relationship Id=\"rId1\" Type=\"{documentRelationships}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"),
                ("[Content_Types].xml", "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">" +
                    "<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>" +
                    "<Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>"),
                ("xl/workbook.xml", $"<workbook xmlns=\"{spreadsheet}\" xmlns:r=\"{documentRelationships}\">" +
                    "<sheets><sheet name=\"Test\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>"),
                ("xl/_rels/workbook.xml.rels", $"<Relationships xmlns=\"{packageRelationships}\">" +
                    $"<Relationship Id=\"rId1\" Type=\"{documentRelationships}/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>"),
                ("xl/worksheets/sheet1.xml", $"<worksheet xmlns=\"{spreadsheet}\"><sheetData>" +
                    $"<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>{needle}</t></is></c></row></sheetData></worksheet>"));
            Package("presentation.pptx",
                ("ppt/presentation.xml", "<p:presentation xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"" +
                    $" xmlns:r=\"{documentRelationships}\"><p:sldIdLst><p:sldId id=\"256\" r:id=\"rId3\"/></p:sldIdLst></p:presentation>"),
                ("ppt/_rels/presentation.xml.rels", $"<Relationships xmlns=\"{packageRelationships}\">" +
                    $"<Relationship Id=\"rId3\" Type=\"{documentRelationships}/slide\" Target=\"slides/slide2.xml\"/></Relationships>"),
                ("ppt/slides/slide2.xml", "<p:sld xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"" +
                    " xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\">" +
                    $"<p:cSld><a:p><a:r><a:t>{needle}</a:t></a:r></a:p></p:cSld></p:sld>"));

            string page = $"BT /F1 12 Tf 72 720 Td ({needle}) Tj ET\n";
            string[] objects = {
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Count 1 /Kids [3 0 R] >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
                $"<< /Length {page.Length} >>\nstream\n{page}endstream"
            };
            var pdf = new System.Text.StringBuilder("%PDF-1.4\n");
            var offsets = new List<int>();
            foreach (var item in objects)
            {
                offsets.Add(pdf.Length);
                pdf.Append($"{offsets.Count} 0 obj\n{item}\nendobj\n");
            }
            int xref = pdf.Length;
            pdf.Append($"xref\n0 {objects.Length + 1}\n0000000000 65535 f \n");
            foreach (int offset in offsets)
                pdf.Append($"{offset:D10} 00000 n \n");
            pdf.Append($"trailer\n<< /Size {objects.Length + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
            File.WriteAllText(Path.Combine(root, "document.pdf"), pdf.ToString(), System.Text.Encoding.ASCII);

            string settings = DraculaSettings.Insert(1, "\"cache_search_content\":true,");
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("search-targets");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            var popup = new Region(client.Width - scale.Pixels(465), scale.Pixels(101),
                scale.Pixels(300), scale.Pixels(105));
            var query = new Region(client.Width - scale.Pixels(307), scale.Pixels(56),
                scale.Pixels(114), scale.Pixels(29));

            void TypeQuery(string value, string capture)
            {
                desktop.Chord(owner, ConsoleModifiers.Control, 'F');
                WaitForFrame(owner, artifacts, capture, frame =>
                    query.Count(frame, DraculaAccent, 14) >= scale.Pixels(5)
                    || query.Count(frame, DraculaSelected, 6) >= scale.Pixels(32)
                        ? null : "The search field did not gain focus.");
                desktop.Chord(owner, ConsoleModifiers.Control, 'A');
                desktop.TypeText(owner, value);
            }
            void Mode(string capture, int offset)
            {
                desktop.Click(owner, client.Width - scale.Pixels(159), scale.Pixels(70));
                WaitForFrame(owner, artifacts, capture, frame =>
                    popup.Count(frame, DraculaPanel, 6) > popup.Area / 3
                        ? null : "The search target selector did not open.");
                desktop.Click(owner, client.Width - scale.Pixels(offset), scale.Pixels(116));
            }
            TypeQuery(needle, "search-targets-name-focus");
            WaitForState(() => SearchResultCount(desktop, 1) > 0, "Default target did not search filenames.");
            int prior = SearchResultCount(desktop, 5);
            Mode("search-targets-content-menu", 195);
            WaitForState(() => SearchResultCount(desktop, 5) > prior,
                "Content search did not find the text, PDF, Word, Excel, and PowerPoint documents.");
            string bodyIndex = Path.Combine(Path.GetDirectoryName(desktop.PreferencesPath)!,
                "search-cache", "content-v1.redb");
            WaitForState(() => File.Exists(bodyIndex), "Enabling the content index did not create its database.");
            prior = SearchResultCount(desktop, 6);
            File.WriteAllText(Path.Combine(root, needle + ".txt"), "Changed to include " + needle);
            WaitForState(() => SearchResultCount(desktop, 6) > prior,
                "An edited file was still excluded by its earlier content index.");

            Mode("search-targets-path-menu", 302);
            desktop.Click(owner, client.Width - scale.Pixels(24), scale.Pixels(70));
            prior = SearchResultCount(desktop, 3);
            TypeQuery(marker, "search-targets-path-focus");
            WaitForState(() => SearchResultCount(desktop, 3) > prior,
                "Nested path search did not return descendants with unrelated filenames.");
            string added = Path.Combine(child, "added.txt");
            prior = SearchResultCount(desktop, 4);
            File.WriteAllText(added, "A nested update");
            WaitForState(() => SearchResultCount(desktop, 4) > prior,
                "A new grandchild file did not refresh the active path search.");
            prior = SearchResultCount(desktop, 3);
            File.Delete(added);
            WaitForState(() => SearchResultCount(desktop, 3) > prior,
                "A deleted grandchild remained in active search results.");
            prior = SearchResultCount(desktop, 1);
            TypeQuery($"paqu  {marker[..^2]}", "search-targets-path-substring-focus");
            WaitForState(() => SearchResultCount(desktop, 1) > prior,
                "Path substrings did not match both the filename and its parent directory.");
            RequireCleanExit(desktop);
        }

        private static int SearchResultCount(PrivateDesktop desktop, int count) =>
            Regex.Matches(desktop.ReadStandardError(), $@"altove_perf search_results [\d.]+ {count}\b").Count;

        private static void ActionHighlight(string executable, string artifacts)
        {
            const int red = 0xc42b1c;
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "action-highlight")).FullName;
            File.WriteAllText(Path.Combine(folder, "highlight-fixture.txt"), "Action highlight fixture");
            const string layout = ",\"context_layouts\":{\"altove_selection\":["
                + "{\"key\":{\"altove\":\"menu:copy\"},\"visible\":true},"
                + "{\"key\":{\"altove\":\"menu:delete\"},\"visible\":true}]}";
            string settings = DraculaSettings.Insert(DraculaSettings.Length - 1, layout);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("action-highlight");
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            WaitForWatchedListing(desktop);

            Region Button(int x, int y) => new Region(x - scale.Pixels(10), y - scale.Pixels(9),
                scale.Pixels(20), scale.Pixels(18));
            int titleY = scale.Pixels(TabCenterY);
            int closeX = client.Width - scale.Pixels(CaptionButtonWidth / 2);
            int minimizeX = client.Width - scale.Pixels(CaptionButtonWidth * 5 / 2);
            var close = Button(closeX, titleY);
            var minimize = Button(minimizeX, titleY);
            desktop.MovePointer(owner, closeX, titleY);
            WaitForFrame(owner, artifacts, "red-window-close", frame =>
                close.Count(frame, red, 5) > close.Area / 2
                    && close.Count(frame, DraculaInk, 24) >= 4
                    ? null : "The window close button did not show its red highlight and glyph.");
            desktop.MovePointer(owner, minimizeX, titleY);
            WaitForFrame(owner, artifacts, "neutral-minimize", frame =>
                close.Count(frame, red, 5) == 0 && minimize.Count(frame, red, 5) == 0
                    ? null : "Hovering minimize was treated as a close action.");

            int deleteX = scale.Pixels(194);
            int toolbarY = scale.Pixels(111);
            var delete = Button(deleteX, toolbarY);
            var firstRow = new Region(scale.Pixels(30), scale.Pixels(170), scale.Pixels(155), scale.Pixels(10));
            desktop.Click(owner, scale.Pixels(96), scale.Pixels(175));
            WaitForFrame(owner, artifacts, "highlight-item-selected", frame =>
                firstRow.Count(frame, DraculaSelected, 7) > firstRow.Area / 2
                    ? null : "The fixture was not selected before testing Delete.");
            desktop.MovePointer(owner, deleteX, toolbarY);
            WaitForFrame(owner, artifacts, "red-toolbar-delete", frame =>
                delete.Count(frame, red, 5) > delete.Area / 2
                    ? null : "Enabled toolbar Delete did not highlight.");
            desktop.Key(owner, Escape);
            WaitForFrame(owner, artifacts, "muted-disabled-delete", frame =>
                delete.Count(frame, red, 5) == 0 && delete.Count(frame, DraculaMuted, 24) >= 4
                    && firstRow.Count(frame, DraculaSelected, 7) == 0
                    ? null : "Disabled toolbar Delete did not return to its muted state.");

            desktop.Click(owner, scale.Pixels(96), scale.Pixels(175), right: true);
            IntPtr menu = WaitForThemedMenu(desktop, owner);
            var first = new Region(scale.Pixels(118), scale.Pixels(10), scale.Pixels(60), scale.Pixels(15));
            var second = new Region(scale.Pixels(118), scale.Pixels(37), scale.Pixels(60), scale.Pixels(15));
            desktop.Key(owner, 0x24); // Home selects Copy.
            WaitForFrame(menu, artifacts, "neutral-menu-copy", frame =>
                first.Count(frame, DraculaSelected, 7) > first.Area / 2 && first.Count(frame, red, 5) == 0
                    ? null : "The Copy item did not keep the regular keyboard focus highlight.");
            desktop.Key(owner, 0x28); // Down selects Delete.
            WaitForFrame(menu, artifacts, "red-menu-delete-focus", frame =>
                second.Count(frame, red, 5) > second.Area / 2
                    ? null : "Keyboard focus on the Delete menu item was not red.");
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).Count == 0, "Escape did not dismiss the menu.");
            RequireCleanExit(desktop);
        }

        private static void MenuKeyboard(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "menu-keys")).FullName;
            File.WriteAllText(Path.Combine(root, "property-fixture.txt"), "Menu keyboard fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("menu-keys");
            var scale = new Scale(desktop.Client(owner).Dpi);
            WaitForWatchedListing(desktop);
            desktop.Click(owner, scale.Pixels(96), scale.Pixels(175));
            var firstRow = new Region(scale.Pixels(30), scale.Pixels(170), scale.Pixels(155), scale.Pixels(10));
            WaitForFrame(owner, artifacts, "keyboard-selected-item", frame =>
                firstRow.Count(frame, DraculaSelected, 7) > firstRow.Area / 2
                    ? null : "The property fixture was not selected before the menu key.");
            desktop.Key(owner, 0x5d); // VK_APPS
            IntPtr menu = WaitForThemedMenu(desktop, owner);
            WaitForFrame(menu, artifacts, "keyboard-item-border", VerifyMenuEdges);
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).Count == 0, "Escape did not close the keyboard-opened popup.");

            desktop.Click(owner, scale.Pixels(330), scale.Pixels(235), right: true);
            menu = WaitForThemedMenu(desktop, owner);
            WaitForFrame(menu, artifacts, "keyboard-root-border", VerifyMenuEdges);
            desktop.Key(owner, 'V');
            IntPtr child = IntPtr.Zero;
            WaitForState(() =>
            {
                child = desktop.ThemedMenus(owner).FirstOrDefault(candidate => candidate != menu);
                return child != IntPtr.Zero;
            }, "The View access key did not open its submenu.");
            WaitForFrame(child, artifacts, "keyboard-submenu-border", VerifyMenuEdges);
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).Count == 1, "Escape did not return to the parent menu.");
            desktop.Chord(owner, ConsoleModifiers.Alt, 'V');
            WaitForState(() => desktop.ThemedMenus(owner).Count == 2, "Alt+V did not open the View submenu.");
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).Count == 1, "Escape did not return to the parent menu.");
            int before = Regex.Matches(desktop.ReadStandardError(), "altove_perf browse_sorted ").Count;
            desktop.Key(owner, 0x74); // F5
            WaitForState(() => desktop.ThemedMenus(owner).Count == 0
                && Regex.Matches(desktop.ReadStandardError(), "altove_perf browse_sorted ").Count > before,
                "F5 did not run the open menu's Refresh action.");

            RequireCleanExit(desktop);
        }

        private static string? VerifyMenuEdges(VisualFrame frame)
        {
            int height = frame.Height - 20;
            int width = frame.Width - 20;
            if (height < 10 || width < 10)
                return "The popup is too small for independent edge checks.";
            var edges = new[]
            {
                ("left", new Region(0, 10, 1, height)),
                ("right", new Region(frame.Width - 1, 10, 1, height)),
                ("top", new Region(10, 0, width, 1)),
                ("bottom", new Region(10, frame.Height - 1, width, 1))
            };
            foreach (var (name, edge) in edges)
                if (edge.Count(frame, DraculaBorder, 3) < edge.Area * 9 / 10)
                    return "The popup border did not paint its " + name + " edge.";
            return null;
        }

        private static void DescendantAddress(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "descendant-address")).FullName;
            string documents = Directory.CreateDirectory(Path.Combine(root, "Users", "FixtureProfile", "Documents")).FullName;
            File.WriteAllText(Path.Combine(documents, "unique-notice-178.txt"), "Descendant address fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("descendant-address");
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            var field = new Region(scale.Pixels(266), scale.Pixels(55), scale.Pixels(425), scale.Pixels(30));
            var filledField = new Region(scale.Pixels(478), scale.Pixels(59), scale.Pixels(235), scale.Pixels(22));
            var popupTop = new Region(scale.Pixels(410), scale.Pixels(87), scale.Pixels(270), scale.Pixels(7));
            var candidateName = new Region(scale.Pixels(176), scale.Pixels(96), scale.Pixels(77), scale.Pixels(23));
            var candidateParent = new Region(scale.Pixels(258), scale.Pixels(96), scale.Pixels(270), scale.Pixels(23));
            WaitForWatchedListing(desktop);

            bool CandidateVisible(VisualFrame frame) => popupTop.Count(frame, DraculaBorder, 12) > scale.Pixels(100)
                && candidateName.Count(frame, DraculaInk, 32) > scale.Pixels(22)
                && candidateParent.Count(frame, DraculaMuted, 32) > scale.Pixels(40);

            void HighlightCandidate(string capture)
            {
                desktop.Key(owner, 0x28); // Down
                WaitForFrame(owner, artifacts, capture + "-highlight", frame =>
                    candidateParent.Count(frame, DraculaSelected, 8) > scale.Pixels(150)
                        ? null : "The descendant candidate did not receive keyboard selection.");
            }

            void Candidate(string query, string capture)
            {
                desktop.Click(owner, client.Width - scale.Pixels(AddressEditButtonFromRight), scale.Pixels(70));
                WaitForFrame(owner, artifacts, capture + "-selected", frame =>
                    field.Count(frame, DraculaSelected, 5) > scale.Pixels(100)
                        ? null : "The full path was not selected for replacement.");
                desktop.TypeText(owner, query);
                WaitForFrame(owner, artifacts, capture, frame =>
                    CandidateVisible(frame) ? null : "The descendant candidate and its path did not render.");
                HighlightCandidate(capture);
            }

            Candidate("user doc", "folder-result");
            const string Listing = "altove_perf browse_sorted ";
            int listings = Regex.Matches(desktop.ReadStandardError(), Listing).Count;
            Directory.CreateDirectory(Path.Combine(root, "watcher-refresh-fixture"));
            WaitForState(() => Regex.Matches(desktop.ReadStandardError(), Listing).Count > listings,
                "The fixture change did not trigger a listing refresh.");
            WaitForFrame(owner, artifacts, "folder-result-refreshed", frame =>
                CandidateVisible(frame) && candidateParent.Count(frame, DraculaSelected, 8) < scale.Pixels(150)
                    ? null : "The current address query was not restored after refreshing the listing.");
            HighlightCandidate("folder-refreshed");
            desktop.Key(owner, 0x0d);
            if (desktop.WaitForWindow("Documents") != owner)
                throw new InvalidOperationException("The matching folder did not open in the existing tab.");
            desktop.NavigationButton(owner, scale.Pixels(320), scale.Pixels(250), forward: false);
            desktop.WaitForWindow("descendant-address");
            Candidate("fixtureprofile unique-notice-178.txt", "file-result");
            desktop.Key(owner, 0x0d);
            if (desktop.WaitForWindow("Documents") != owner || desktop.ExplorerWindows().Count != 1)
                throw new InvalidOperationException("The file candidate did not open its parent in the existing tab.");
            desktop.NavigationButton(owner, scale.Pixels(320), scale.Pixels(250), forward: false);
            desktop.WaitForWindow("descendant-address");
            Candidate("fixtureprofile unique-notice-178.txt", "file-fill-result");
            desktop.Key(owner, 0x09); // Tab fills the containing directory, then recreates suggestions there.
            WaitForFrame(owner, artifacts, "file-filled-parent", frame =>
                popupTop.Count(frame, DraculaBorder, 12) < scale.Pixels(100)
                    && filledField.Count(frame, DraculaInk, 32) > scale.Pixels(95)
                    ? null : "The file candidate did not fill the destination folder into the address field.");
            desktop.Key(owner, 0x0d);
            if (desktop.WaitForWindow("Documents") != owner)
                throw new InvalidOperationException("The filled file destination was not its parent folder.");
            RequireCleanExit(desktop);
        }

        private static void PaneToolbar(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "pane-toolbar")).FullName;
            string settings = DraculaSettings[..^1] + ",\"details\":false,\"preview\":false,\"appearance\":{\"text_size\":16,\"items\":{"
                + "\"toolbar:new-folder\":\"text_only\","
                + string.Join(",", new[] { "cut", "copy", "paste", "rename", "delete", "view", "sort", "group" }
                    .Select(key => $"\"toolbar:{key}\":\"both\"")) + "}}}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("pane-toolbar");
            WaitForWatchedListing(desktop);
            var initial = desktop.Client(owner);
            var scale = new Scale(initial.Dpi);

            (int X, int Y)? FindSeparator(VisualFrame frame)
            {
                int top = scale.Pixels(93), bottom = scale.Pixels(129);
                int x = Enumerable.Range(scale.Pixels(22), scale.Pixels(29)).FirstOrDefault(column =>
                    frame.CountColor(column, top, 1, bottom - top, DraculaBorder, 8) >= scale.Pixels(11));
                if (x == 0)
                    return null;
                var rows = Enumerable.Range(top, bottom - top)
                    .Where(row => frame.CountColor(x, row, 1, 1, DraculaBorder, 8) == 1)
                    .ToArray();
                return (x, rows[scale.Pixels(7)]);
            }

            (int SeparatorX, int LabelWidth) CaptureSpacing(string name, Func<int, int, bool> matches)
            {
                var measured = (SeparatorX: 0, LabelWidth: 0);
                WaitForFrame(owner, artifacts, name, frame =>
                {
                    if (FindSeparator(frame) is not { } separator)
                        return "The toolbar separator is missing.";
                    int top = separator.Y - scale.Pixels(9);
                    var label = Enumerable.Range(separator.X + scale.Pixels(3), scale.Pixels(145)).Where(x =>
                        frame.CountColor(x, top, 1, scale.Pixels(18), DraculaInk, 32) > 0).ToArray();
                    if (label.Length == 0)
                        return "The text-only New Folder label is missing.";
                    measured = (separator.X, label[^1] - label[0] + 1);
                    return matches(measured.SeparatorX, measured.LabelWidth) ? null
                        : $"Unexpected separator position {measured.SeparatorX} and text width {measured.LabelWidth}.";
                });
                return measured;
            }

            var wide = CaptureSpacing("toolbar-wide", (padding, text) =>
                padding >= scale.Pixels(42) && text > scale.Pixels(65));
            desktop.ResizeWindow(owner, scale.Pixels(900), scale.Pixels(560));
            WaitForState(() => desktop.Client(owner).Width <= scale.Pixels(900), "The toolbar fixture did not reach the intermediate width.");
            int intermediateWidth = desktop.Client(owner).Width;
            var tighter = CaptureSpacing("toolbar-smaller-padding", (padding, text) =>
                padding < wide.SeparatorX - scale.Pixels(2) && padding > scale.Pixels(26)
                    && Math.Abs(text - wide.LabelWidth) <= scale.Pixels(2));
            desktop.ResizeWindow(owner, scale.Pixels(720), scale.Pixels(560));
            WaitForState(() => desktop.Client(owner).Width < intermediateWidth, "The toolbar fixture did not become narrow.");
            CaptureSpacing("toolbar-smaller-font", (padding, text) =>
                Math.Abs(padding - scale.Pixels(24)) <= scale.Pixels(2)
                    && text < tighter.LabelWidth - scale.Pixels(3));
            int right = desktop.Client(owner).Width;
            int y = 0, navigation = 0, details = 0, preview = 0, preferences = 0;
            Region Button(int x) => new Region(x - scale.Pixels(8), y - scale.Pixels(8), scale.Pixels(16), scale.Pixels(16));
            bool Pressed(VisualFrame frame, int x) => Button(x).Count(frame, DraculaSelected, 10) > Button(x).Area / 2;
            WaitForFrame(owner, artifacts, "toolbar-fixed-controls", frame =>
            {
                if (FindSeparator(frame) is not { } separator)
                    return "A vertical separator did not render beside the navigation control.";
                y = separator.Y;
                int iconTop = y - scale.Pixels(8);
                int iconHeight = scale.Pixels(16);
                bool HasInk(int x) => frame.CountColor(x, iconTop, 1, iconHeight, DraculaInk, 32) > 0;
                var navigationPixels = Enumerable.Range(0, separator.X).Where(HasInk).ToArray();
                if (navigationPixels.Length < scale.Pixels(6))
                    return "The navigation control did not render at the left of its separator.";
                navigation = (navigationPixels[0] + navigationPixels[^1]) / 2;

                // Read the control locations after the padding fit instead of assuming a fixed button width.
                var controls = new List<(int Left, int Right)>();
                foreach (int x in Enumerable.Range(right - scale.Pixels(115), scale.Pixels(115)).Where(HasInk))
                {
                    if (controls.Count == 0 || x - controls[^1].Right > scale.Pixels(4))
                        controls.Add((x, x));
                    else
                        controls[^1] = (controls[^1].Left, x);
                }
                if (controls.Count < 3)
                    return "The three fixed controls did not render on the right of the narrow toolbar.";
                int Center(int index) => (controls[index].Left + controls[index].Right) / 2;
                details = Center(controls.Count - 3);
                preview = Center(controls.Count - 2);
                preferences = Center(controls.Count - 1);
                return null;
            });
            bool Saved(string property, bool value)
            {
                using var data = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                return data.RootElement.TryGetProperty(property, out var actual) && actual.GetBoolean() == value;
            }
            var sidebar = new Region(scale.Pixels(16), scale.Pixels(210), scale.Pixels(120), scale.Pixels(35));
            desktop.Click(owner, navigation, y);
            WaitForState(() => Saved("sidebar", true), "The left navigation control did not save the visible pane.");
            WaitForFrame(owner, artifacts, "toolbar-navigation-on", frame =>
                Pressed(frame, navigation) && sidebar.Count(frame, DraculaPanel, 6) > sidebar.Area / 2
                    ? null : "The navigation pane did not open with a highlighted toolbar button.");
            desktop.Click(owner, navigation, y);
            WaitForState(() => Saved("sidebar", false), "The left navigation control did not save the hidden pane.");
            WaitForFrame(owner, artifacts, "toolbar-navigation-off", frame =>
                !Pressed(frame, navigation) && sidebar.Count(frame, DraculaPanel, 6) < sidebar.Area / 2
                    ? null : "The navigation pane did not close with the toolbar button switched off.");
            desktop.Click(owner, details, y);
            WaitForState(() => Saved("details", true) && Saved("preview", false), "Details did not toggle independently.");
            var pane = new Region(right - scale.Pixels(130), scale.Pixels(210), scale.Pixels(90), scale.Pixels(22));
            WaitForFrame(owner, artifacts, "toolbar-details-on", frame =>
                Pressed(frame, details) && !Pressed(frame, preview) && pane.Count(frame, DraculaPanel, 6) > pane.Area / 2
                    ? null : "Details did not open or its button did not reflect the active pane.");
            desktop.Click(owner, preview, y);
            WaitForState(() => Saved("details", true) && Saved("preview", true), "Preview did not toggle independently.");
            WaitForFrame(owner, artifacts, "toolbar-both-on", frame => Pressed(frame, details) && Pressed(frame, preview)
                ? null : "The toolbar did not indicate both enabled panes.");
            desktop.Click(owner, details, y);
            WaitForState(() => Saved("details", false) && Saved("preview", true), "Details could not be disabled with Preview open.");
            WaitForFrame(owner, artifacts, "toolbar-preview-on", frame => !Pressed(frame, details) && Pressed(frame, preview)
                ? null : "The toolbar did not indicate Preview remaining enabled.");
            desktop.Click(owner, preferences, y);
            var settingsHeader = new Region(scale.Pixels(18), scale.Pixels(63), scale.Pixels(75), scale.Pixels(34));
            WaitForFrame(owner, artifacts, "toolbar-right-settings", frame =>
                settingsHeader.Count(frame, DraculaInk, 24) > 18 ? null : "Settings was not reachable at the far right.");
            RequireCleanExit(desktop);
        }

        private static void ToolbarDropdown(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "dropdown-root")).FullName;
            string settings = DraculaSettings[..^1] + ",\"appearance\":{\"items\":{"
                + string.Join(",", new[] { "new-folder", "cut", "copy", "paste", "rename", "delete" }
                    .Select(key => $"\"toolbar:{key}\":\"hidden\""))
                + "," + string.Join(",", new[] { "navigation-pane", "view", "sort", "group" }
                    .Select(key => $"\"toolbar:{key}\":\"icon_only\"")) + "}}}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("dropdown-root");
            WaitForWatchedListing(desktop);
            var scale = new Scale(desktop.Client(owner).Dpi);
            // The fixture uses full-width icon buttons. Padding, navigation, separator, and gap precede the first menu.
            const int firstMenuLeft = 8 + 32 + 11 + 2;
            const int menuStride = 50 + 2;
            const int buttonBottomY = 123;
            var names = new[] { "view", "sort", "group" };
            for (int index = 0; index < names.Length; index++)
            {
                string name = names[index];
                int left = firstMenuLeft + index * menuStride;
                WindowBounds OpenAt(int x, int y, string capture)
                {
                    desktop.Click(owner, scale.Pixels(x), scale.Pixels(y));
                    IntPtr menu = WaitForThemedMenu(desktop, owner);
                    WaitForFrame(menu, artifacts, capture, frame =>
                        frame.CountColor(2, 2, frame.Width - 4, frame.Height - 4, DraculaSurface, 5) > 100
                            ? null : "The dropdown did not paint.");
                    WindowBounds bounds = desktop.Bounds(menu);
                    desktop.Key(owner, Escape);
                    WaitForState(() => desktop.FindThemedMenu(owner) == IntPtr.Zero,
                        "Escape did not close the dropdown.");
                    return bounds;
                }

                WindowBounds first = OpenAt(left + 6, buttonBottomY - 18, $"dropdown-{name}-first");
                WindowBounds second = OpenAt(left + 43, buttonBottomY - 7, $"dropdown-{name}-second");
                var buttonBottom = desktop.ScreenCoordinates(owner, scale.Pixels(left), scale.Pixels(buttonBottomY));
                if (first != second
                    || Math.Abs(first.X - buttonBottom.X) > scale.Pixels(2)
                    || Math.Abs(first.Y - buttonBottom.Y) > scale.Pixels(5))
                    throw new InvalidOperationException(
                        $"The {name} dropdown did not remain below its button. Expected near {buttonBottom}, got {first} and {second}.");
            }
            RequireCleanExit(desktop);
        }

        private static void AddressClickMode(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "address-click-root")).FullName;
            const string name = "日本語🚲";
            Directory.CreateDirectory(Path.Combine(root, name));
            string settings = DraculaSettings.Insert(1, "\"address_click\":\"end\",");
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("address-click-root");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            desktop.Click(owner, client.Width - scale.Pixels(AddressEditButtonFromRight), scale.Pixels(70));
            var field = new Region(scale.Pixels(118), scale.Pixels(55),
                client.Width - scale.Pixels(418), scale.Pixels(30));
            WaitForFrame(owner, artifacts, "address-end-caret", frame =>
                field.Count(frame, DraculaAccent, 12) >= scale.Pixels(8)
                && field.Count(frame, DraculaSelected, 5) < scale.Pixels(60)
                    ? null : "The address editor did not show a caret without a selection.");
            desktop.TypeText(owner, "\\" + name);
            desktop.Key(owner, 0x0d);
            if (desktop.WaitForWindow(name) != owner)
                throw new InvalidOperationException("Clicking the pencil did not append to the current path.");
            desktop.Chord(owner, ConsoleModifiers.Control, 'L');
            WaitForFrame(owner, artifacts, "address-shortcut-selection", frame =>
                field.Count(frame, DraculaSelected, 5) > scale.Pixels(80)
                    ? null : "Ctrl+L did not select the address.");
            desktop.TypeText(owner, root);
            desktop.Key(owner, 0x0d);
            if (desktop.WaitForWindow("address-click-root") != owner)
                throw new InvalidOperationException("Ctrl+L did not replace the entire path in end-caret mode.");
            RequireCleanExit(desktop);
        }

        private static void AppIcon(string executable, string artifacts)
        {
            const int fill = 0x27d34d;
            const int outline = 0xf05a28;
            const string rootName = "app-icon-root";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, rootName)).FullName;

            bool HasColors(VisualFrame frame, int interior, int edge, int tolerance = 8) =>
                frame.CountColor(0, 0, frame.Width, frame.Height, interior, tolerance) >= 8
                && frame.CountColor(0, 0, frame.Width, frame.Height, edge, tolerance) >= 3;

            if (FileVersionInfo.GetVersionInfo(executable).FileDescription != "Altove")
                throw new InvalidOperationException("The executable file description was not Altove.");
            VisualFrame embedded = VisualCapture.CaptureIconFile(executable);
            embedded.Save(Path.Combine(artifacts, "executable-icon.png"));
            if (!HasColors(embedded, 0x126e70, 0x183036))
                throw new InvalidOperationException("The executable icon did not use the default Material folder colors.");

            void WindowIcon(PrivateDesktop desktop, IntPtr window, string name, int interior, int edge)
            {
                WaitForState(() =>
                {
                    try
                    {
                        VisualFrame frame = desktop.CaptureWindowIcon(window, large: true);
                        if (!HasColors(frame, interior, edge))
                            return false;
                        frame.Save(Path.Combine(artifacts, name + ".png"));
                        return true;
                    }
                    catch (InvalidOperationException) { return false; }
                    catch (System.ComponentModel.Win32Exception) { return false; }
                }, $"The large window icon did not draw both expected colors ({name}).");
                VisualFrame small = desktop.CaptureWindowIcon(window, large: false);
                if (!HasColors(small, interior, edge, 44))
                    throw new InvalidOperationException($"The small window icon did not draw both colors ({name}).");
                small.Save(Path.Combine(artifacts, name + "-small.png"));

                // Each profile keeps a single icon path so a pin can keep using it after a color change.
                string iconPath = Path.Combine(Path.GetDirectoryName(desktop.PreferencesPath)!, "app-icons", "taskbar.ico");
                string relaunchedExe = Path.Combine(Path.GetDirectoryName(desktop.StandardOutputPath)!, "altove.exe");
                WaitForState(() =>
                {
                    var pin = desktop.TaskbarRelaunch(window);
                    if (pin.AppId != "Ki2Neon.Altove" || pin.DisplayName != "Altove"
                        || !string.Equals(pin.Command, $"\"{relaunchedExe}\"", StringComparison.OrdinalIgnoreCase)
                        || !string.Equals(pin.Icon, iconPath + ",0", StringComparison.OrdinalIgnoreCase)
                        || !File.Exists(iconPath))
                        return false;
                    VisualFrame icon = VisualCapture.CaptureIconFile(iconPath);
                    if (!HasColors(icon, interior, edge))
                        return false;
                    icon.Save(Path.Combine(artifacts, name + "-pin.png"));
                    return true;
                }, $"The taskbar relaunch properties or icon did not match the window ({name}).");
            }

            string savedSettings;
            using (var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings))
            {
                IntPtr owner = desktop.WaitForWindow(rootName);
                WindowIcon(desktop, owner, "window-default", DraculaAccent, DraculaInk);
                desktop.Chord(owner, ConsoleModifiers.Control, 'N');
                WaitForState(() => desktop.ExplorerWindows().Count == 2, "Altove did not open a second window.");
                IntPtr other = desktop.ExplorerWindows().Single(window => window != owner);
                WindowIcon(desktop, other, "second-window-default", DraculaAccent, DraculaInk);
                SetAppIconColors(desktop, owner, artifacts, fill, outline);
                WindowIcon(desktop, owner, "window-updated", fill, outline);
                WindowIcon(desktop, other, "second-window-updated", fill, outline);
                desktop.CloseWindow(other);
                WaitForState(() => desktop.ExplorerWindows().Count == 1, "The second window did not close.");
                RequireCleanExit(desktop);
                savedSettings = ReadShared(desktop.PreferencesPath);
            }
            using var restarted = new PrivateDesktop(executable, root, Path.Combine(artifacts, "restart profile"), savedSettings);
            IntPtr reopened = restarted.WaitForWindow(rootName);
            WindowIcon(restarted, reopened, "window-reopened", fill, outline);
            ResetAppIconFill(restarted, reopened, artifacts, fill, outline);
            WindowIcon(restarted, reopened, "window-reset-fill", DraculaAccent, outline);
            RequireCleanExit(restarted);
        }

        private static (int SwatchX, int HexX, int FillY, int OutlineY, Region Preview) OpenAppIconSettings(
            PrivateDesktop desktop, IntPtr window, string artifacts, int fill, int outline, string capture)
        {
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
            int swatchX = left + scale.Pixels(351);
            int fieldX = left + scale.Pixels(411);
            var header = new Region(left + scale.Pixels(10), top + scale.Pixels(8), scale.Pixels(62), scale.Pixels(32));
            var swatches = new Region(swatchX - scale.Pixels(4), top + scale.Pixels(80),
                scale.Pixels(8), scale.Pixels(180));
            var preview = new Region(left + scale.Pixels(170), top + scale.Pixels(86),
                scale.Pixels(80), scale.Pixels(162));
            desktop.Click(window, client.Width - scale.Pixels(28), scale.Pixels(108));
            WaitForFrame(window, artifacts, capture + "-settings", frame =>
                header.Count(frame, DraculaInk, 25) > 10 ? null : "Settings did not open.");
            desktop.TypeText(window, "app icon");
            VisualFrame before = WaitForFrame(window, artifacts, capture + "-search", frame =>
                swatches.Count(frame, fill, 8) > scale.Pixels(75)
                && swatches.Count(frame, outline, 8) > scale.Pixels(75)
                    ? null : "The two app icon swatches were not drawn.");
            int fillY = swatches.FindFirstRow(before, fill) + scale.Pixels(11);
            int outlineY = swatches.FindFirstRow(before, outline) + scale.Pixels(11);
            return (swatchX, fieldX, fillY, outlineY, preview);
        }

        private static void SetAppIconColors(PrivateDesktop desktop, IntPtr window,
            string artifacts, int fill, int outline)
        {
            var fields = OpenAppIconSettings(desktop, window, artifacts, DraculaAccent, DraculaInk, "app-icon");
            var scale = new Scale(desktop.Client(window).Dpi);
            desktop.Click(window, fields.SwatchX, fields.FillY);
            IntPtr picker = IntPtr.Zero;
            WaitForState(() => (picker = desktop.FindThemedMenu(window)) != IntPtr.Zero,
                "The app icon swatch did not open its owned Windows color picker.");
            desktop.CloseWindow(picker);
            WaitForState(() => desktop.FindThemedMenu(window) == IntPtr.Zero,
                "Cancelling the color picker did not dismiss it.");

            void EnterHex(int y, int rgb)
            {
                desktop.Click(window, fields.HexX, y);
                var field = new Region(fields.HexX - scale.Pixels(42), y - scale.Pixels(13),
                    scale.Pixels(115), scale.Pixels(26));
                WaitForFrame(window, artifacts, $"app-icon-field-{rgb:X6}", frame =>
                    field.Count(frame, DraculaAccent, 12) >= scale.Pixels(6)
                        ? null : "The hexadecimal color input was not focused.");
                desktop.Chord(window, ConsoleModifiers.Control, 'A');
                desktop.TypeText(window, $"#{rgb:X6}");
            }
            EnterHex(fields.FillY, fill);
            EnterHex(fields.OutlineY, outline);
            WaitForFrame(window, artifacts, "app-icon-preview", frame =>
                fields.Preview.Count(frame, fill, 8) > scale.Pixels(90)
                && fields.Preview.Count(frame, outline, 8) > scale.Pixels(50)
                    ? null : "The preview did not show both draft colors.");
            desktop.Key(window, 0x0d);
            WaitForSavedAppIcon(desktop, fill, outline);
        }

        private static void ResetAppIconFill(PrivateDesktop desktop, IntPtr window,
            string artifacts, int fill, int outline)
        {
            var fields = OpenAppIconSettings(desktop, window, artifacts, fill, outline, "app-icon-reset");
            var scale = new Scale(desktop.Client(window).Dpi);
            desktop.Click(window, fields.HexX + scale.Pixels(135), fields.FillY);
            WaitForFrame(window, artifacts, "app-icon-reset-preview", frame =>
                fields.Preview.Count(frame, DraculaAccent, 8) > scale.Pixels(90)
                && fields.Preview.Count(frame, outline, 8) > scale.Pixels(50)
                    ? null : "Resetting the fill did not keep the custom outline.");
            desktop.Click(window, fields.HexX, fields.FillY);
            var field = new Region(fields.HexX - scale.Pixels(42), fields.FillY - scale.Pixels(13),
                scale.Pixels(115), scale.Pixels(26));
            WaitForFrame(window, artifacts, "app-icon-reset-field", frame =>
                field.Count(frame, DraculaAccent, 12) >= scale.Pixels(6)
                    ? null : "The reset color input was not focused.");
            desktop.Key(window, 0x0d);
            WaitForSavedAppIcon(desktop, null, outline);
        }

        private static void WaitForSavedAppIcon(PrivateDesktop desktop, int? fill, int? outline)
        {
            WaitForState(() =>
            {
                using var data = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                if (!data.RootElement.GetProperty("appearance").TryGetProperty("app_icon", out var icon))
                    return false;
                int? SavedColor(string name) => icon.TryGetProperty(name, out var saved) ? saved.GetInt32() : null;
                return SavedColor("fill") == fill && SavedColor("outline") == outline;
            }, "The customized app icon colors were not saved.");
        }

        private static void LoadingProgress(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "progress-root")).FullName;
            string folder = Directory.CreateDirectory(Path.Combine(root, "progress-folder")).FullName;
            string images = Directory.CreateDirectory(Path.Combine(root, "progress-images")).FullName;
            const string query = "progress-hit";
            File.WriteAllText(Path.Combine(folder, query + ".txt"), query);
            for (int i = 0; i < 3; i++)
                File.WriteAllText(Path.Combine(folder, $"other-{i:00}.txt"), "");
            string image = Path.Combine(images, "sample.png");
            File.WriteAllBytes(image, Convert.FromBase64String(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII="));

            void Navigate(PrivateDesktop desktop, IntPtr owner, string path)
            {
                desktop.Chord(owner, ConsoleModifiers.Control, 'L');
                desktop.TypeText(owner, path);
                desktop.Key(owner, 0x0d);
            }
            void Bar(IntPtr owner, Scale scale, string name, bool visible, double? expectedFill = null)
            {
                WaitForFrame(owner, artifacts, name, frame =>
                {
                    var right = new Region(frame.Width - scale.Pixels(92), frame.Height - scale.Pixels(24),
                        scale.Pixels(89), scale.Pixels(17));
                    int filled = right.Count(frame, DraculaAccent, 8);
                    int track = right.Count(frame, DraculaBorder, 8);
                    int bar = filled + track;
                    if ((bar > scale.Pixels(28) * scale.Pixels(3)) != visible)
                        return $"The status progress bar should be {(visible ? "visible" : "hidden")}.";
                    if (expectedFill is double fraction && Math.Abs((double)filled / bar - fraction) > 0.1)
                        return $"The filled area should be near {fraction:P0}.";
                    return null;
                });
            }

            string browseCase = Directory.CreateDirectory(Path.Combine(artifacts, "browse-search")).FullName;
            using (var desktop = new PrivateDesktop(executable, root, browseCase, DraculaSettings,
                extraEnvironment: new Dictionary<string, string>
                {
                    ["ALTOVE_TEST_PROGRESS_PATH"] = folder,
                    ["ALTOVE_TEST_PROGRESS_QUERY"] = query
                }))
            {
                IntPtr owner = desktop.WaitForWindow("progress-root");
                var scale = new Scale(desktop.Client(owner).Dpi);
                WaitForWatchedListing(desktop);
                Navigate(desktop, owner, folder);
                Bar(owner, scale, "folder-progress", true);
                desktop.WaitForWindow("progress-folder");
                Bar(owner, scale, "folder-finished", false);
                desktop.Chord(owner, ConsoleModifiers.Control, 'F');
                desktop.TypeText(owner, query);
                Bar(owner, scale, "search-progress", true, 0.5);
                WaitForState(() => SearchResultCount(desktop, 1) > 0, "The delayed search did not find its item.");
                Bar(owner, scale, "search-finished", false);
                RequireCleanExit(desktop);
            }

            foreach (bool preview in new[] { true, false })
            {
                if (!preview)
                    File.Copy(image, Path.Combine(images, "00-ready.png"), overwrite: true);
                string name = preview ? "preview" : "thumbnail";
                string imageCase = Directory.CreateDirectory(Path.Combine(artifacts, name)).FullName;
                string settings = preview
                    ? DraculaSettings.Insert(1, "\"preview\":true,")
                    : DraculaSettings.Insert(1, "\"default_view\":{\"layout\":\"icons_large\"},");
                using var desktop = new PrivateDesktop(executable, preview ? images : root, imageCase, settings,
                    extraEnvironment: new Dictionary<string, string> { ["ALTOVE_TEST_PROGRESS_PATH"] = image });
                IntPtr owner = desktop.WaitForWindow(preview ? "progress-images" : "progress-root");
                var scale = new Scale(desktop.Client(owner).Dpi);
                WaitForWatchedListing(desktop);
                if (preview)
                    desktop.Click(owner, scale.Pixels(114), scale.Pixels(180));
                else
                    Navigate(desktop, owner, images);
                Bar(owner, scale, name + "-progress", true, preview ? 0.0 : 0.5);
                Bar(owner, scale, name + "-finished", false);
                RequireCleanExit(desktop);
            }
        }

        private static void IconLabels(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "icon-labels")).FullName;
            Directory.CreateDirectory(Path.Combine(folder, "01-日本語の長いフォルダー名連続表示確認テスト"));
            File.WriteAllText(Path.Combine(folder, "02-LongUnbrokenFileNameForIconWrapping.txt"), "Icon labels");
            foreach (var (layout, image) in new[] { ("icons_small", 20), ("icons_medium", 40), ("icons_large", 84), ("icons_extra_large", 140) })
            {
                string directory = Directory.CreateDirectory(Path.Combine(artifacts, layout)).FullName;
                string settings = DraculaSettings[..^1] + $",\"default_view\":{{\"layout\":\"{layout}\"}},\"appearance\":{{\"text_size\":20,\"narrow\":\"icons\"}}}}";
                using var desktop = new PrivateDesktop(executable, folder, directory, settings);
                IntPtr owner = desktop.WaitForWindow("icon-labels");
                var scale = new Scale(desktop.Client(owner).Dpi);
                int cell = Math.Max(90, image + 4);
                Region Name(int column) => new Region(scale.Pixels(3 + column * (cell + 2)),
                    scale.Pixels(132 + image), scale.Pixels(cell - 6), scale.Pixels(layout == "icons_small" ? 26 : 50));
                WaitForFrame(owner, directory, "icon-labels", frame =>
                    Name(0).Count(frame, DraculaInk, 25) > scale.Pixels(18)
                    && Name(1).Count(frame, DraculaInk, 25) > scale.Pixels(18)
                        ? null : $"A {layout} folder or file label was missing under its icon.");
                RequireCleanExit(desktop);
            }

            string narrowDirectory = Directory.CreateDirectory(Path.Combine(artifacts, "narrow")).FullName;
            string narrowSettings = DraculaSettings.Replace("\"sidebar\":false", "\"sidebar\":true")[..^1]
                + ",\"details\":true,\"default_view\":{\"layout\":\"icons_large\"},\"appearance\":{"
                + "\"text_size\":20,\"narrow\":\"icons\",\"pane_widths\":{\"sidebar\":600,\"info\":600}}}";
            using var narrow = new PrivateDesktop(executable, folder, narrowDirectory, narrowSettings);
            IntPtr narrowOwner = narrow.WaitForWindow("icon-labels");
            var narrowClient = narrow.Client(narrowOwner);
            var narrowScale = new Scale(narrowClient.Dpi);
            var narrowName = new Region(narrowClient.Width / 2 - narrowScale.Pixels(19),
                narrowScale.Pixels(176), narrowScale.Pixels(38), narrowScale.Pixels(22));
            WaitForFrame(narrowOwner, narrowDirectory, "narrow-icon-label", frame =>
                narrowName.Count(frame, DraculaInk, 25) > narrowScale.Pixels(12)
                    ? null : "The explicitly selected icon view dropped its label at the narrow fallback boundary.");
            RequireCleanExit(narrow);
        }

        private static void BlankClick(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "blank-click")).FullName;
            string child = Directory.CreateDirectory(Path.Combine(root, "candidate-folder")).FullName;
            File.WriteAllText(Path.Combine(root, "find-target.txt"), "Blank click fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("blank-click");
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            WaitForWatchedListing(desktop);

            var selection = new Region(scale.Pixels(120), scale.Pixels(168), scale.Pixels(42), scale.Pixels(12));
            bool Selected(VisualFrame frame) => selection.Count(frame, DraculaSelected, 8) > selection.Area / 2;
            void ClickListSpace() => desktop.Click(owner, scale.Pixels(270), scale.Pixels(395));

            desktop.Click(owner, scale.Pixels(220), scale.Pixels(174));
            WaitForFrame(owner, artifacts, "blank-before-selection", frame => Selected(frame) ? null : "The file row was not selected.");
            ClickListSpace();
            WaitForFrame(owner, artifacts, "blank-after-selection", frame => !Selected(frame) ? null : "The blank list click left a row selected.");

            desktop.Click(owner, scale.Pixels(220), scale.Pixels(174));
            desktop.Key(owner, 0x71); // F2
            var renameInput = new Region(scale.Pixels(130), scale.Pixels(132), scale.Pixels(270), scale.Pixels(24));
            WaitForFrame(owner, artifacts, "blank-rename-start", frame =>
                renameInput.Count(frame, DraculaSelected, 5) > scale.Pixels(60) ? null : "The rename field did not select its initial value.");
            desktop.TypeText(owner, "unsaved-rename");
            ClickListSpace();
            WaitForFrame(owner, artifacts, "blank-rename-canceled", frame =>
                !Selected(frame) && renameInput.Count(frame, DraculaSelected, 5) == 0 ? null : "Blank click did not close the rename editor.");
            if (!Directory.Exists(child) || Directory.Exists(Path.Combine(root, "unsaved-rename")))
                throw new InvalidOperationException("Blank click applied an unconfirmed rename.");

            var address = new Region(scale.Pixels(151), scale.Pixels(55), scale.Pixels(400), scale.Pixels(28));
            var suggestion = new Region(scale.Pixels(410), scale.Pixels(87), scale.Pixels(270), scale.Pixels(7));
            VisualFrame breadcrumbs = WaitForFrame(owner, artifacts, "blank-breadcrumbs", _ => null);
            desktop.Chord(owner, ConsoleModifiers.Control, 0x4c); // Ctrl+L
            desktop.TypeText(owner, "candidate");
            WaitForFrame(owner, artifacts, "blank-address-draft", frame =>
                suggestion.Count(frame, DraculaBorder, 12) > scale.Pixels(100) ? null : "The draft did not produce an address suggestion.");
            ClickListSpace();
            WaitForFrame(owner, artifacts, "blank-address-canceled", frame =>
                suggestion.Count(frame, DraculaBorder, 12) < scale.Pixels(20)
                && address.CountDifferent(breadcrumbs, frame, 8) < scale.Pixels(10)
                    ? null : "Blank click did not restore the breadcrumbs and hide address suggestions.");

            var query = new Region(client.Width - scale.Pixels(293), scale.Pixels(54), scale.Pixels(94), scale.Pixels(30));
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46); // Ctrl+F
            desktop.TypeText(owner, "find-target");
            WaitForState(() => Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf search_results [\d.]+ 1"),
                "The focused search did not find its fixture.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x41); // Ctrl+A
            VisualFrame selectedQuery = WaitForFrame(owner, artifacts, "blank-search-focused", frame =>
                query.Count(frame, DraculaSelected, 5) > scale.Pixels(45) ? null : "The search text was not selected.");
            desktop.Click(owner, scale.Pixels(260), client.Height - scale.Pixels(15));
            WaitForFrame(owner, artifacts, "blank-search-unfocused", frame =>
                query.Count(frame, DraculaSelected, 5) == 0 && query.Count(frame, DraculaAccent, 5) == 0
                    ? null : "The status bar blank click left search focused.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46);
            WaitForFrame(owner, artifacts, "blank-search-unchanged", frame =>
                query.CountDifferent(selectedQuery, frame, 8) < scale.Pixels(10) ? null : "Defocus changed the active search query.");
            desktop.TypeText(owner, "no-matching-file-name-847");
            WaitForState(() => Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf search_results [\d.]+ 0"),
                "The search did not reach an empty file list.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x41);
            WaitForFrame(owner, artifacts, "blank-empty-search-focused", frame =>
                query.Count(frame, DraculaSelected, 5) > scale.Pixels(45) ? null : "The empty search text was not selected.");
            ClickListSpace();
            WaitForFrame(owner, artifacts, "blank-empty-search-unfocused", frame =>
                query.Count(frame, DraculaSelected, 5) == 0 ? null : "Clicking the empty list left search focused.");

            desktop.Click(owner, client.Width - scale.Pixels(28), scale.Pixels(108));
            int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16), (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
            var settingsTitle = new Region(left + scale.Pixels(10), top + scale.Pixels(8), scale.Pixels(62), scale.Pixels(32));
            var settingsQuery = new Region(left + scale.Pixels(75), top + scale.Pixels(12), scale.Pixels(370), scale.Pixels(26));
            WaitForFrame(owner, artifacts, "blank-settings-open", frame =>
                settingsTitle.Count(frame, DraculaInk, 25) > 10 ? null : "Settings did not open.");
            desktop.TypeText(owner, "no-matching-settings-847");
            desktop.Key(owner, 0x24); // Home is queued after the text messages.
            var settingsCaretStart = new Region(left + scale.Pixels(99), top + scale.Pixels(18), scale.Pixels(9), scale.Pixels(22));
            WaitForFrame(owner, artifacts, "blank-settings-typed", frame =>
                settingsQuery.Count(frame, DraculaInk, 24) > scale.Pixels(80)
                && settingsCaretStart.Count(frame, DraculaAccent, 10) > scale.Pixels(8)
                    ? null : "The settings query and caret did not reach the ready state.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x41);
            VisualFrame settingsFocused = WaitForFrame(owner, artifacts, "blank-settings-focused", frame =>
                settingsQuery.Count(frame, DraculaSelected, 5) > scale.Pixels(45) ? null : "The settings query was not selected.");
            desktop.Click(owner, left + scale.Pixels(34), top + scale.Pixels(520));
            WaitForFrame(owner, artifacts, "blank-settings-unfocused", frame =>
                settingsQuery.Count(frame, DraculaSelected, 5) < scale.Pixels(20) && settingsQuery.Count(frame, DraculaAccent, 5) == 0
                && settingsTitle.Count(frame, DraculaInk, 25) > 10
                    ? null : "Settings blank click did not remove focus without closing the panel.");
            desktop.Chord(owner, ConsoleModifiers.Control, 0x46);
            WaitForFrame(owner, artifacts, "blank-settings-unchanged", frame =>
                settingsQuery.CountDifferent(settingsFocused, frame, 8) < scale.Pixels(10)
                    ? null : "Blank click removed the settings search value.");
            RequireCleanExit(desktop);
        }

        private static void OutboundFileDrag(string executable, string artifacts)
        {
            const string title = "outbound-file-drag";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, title)).FullName;
            string folder = Directory.CreateDirectory(Path.Combine(root, "フォルダー fixture")).FullName;
            string file = Path.Combine(root, "ファイル fixture.txt");
            File.WriteAllText(file, "Outbound OLE fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow(title);
            WaitForWatchedListing(desktop);
            var bounds = desktop.Bounds(owner);
            if (bounds.X < 160 && bounds.Y < 120)
                desktop.OffsetWindow(owner, 160 - bounds.X, 0);

            // On a non-input desktop OLE has no live pointer position. Place the independent
            // receiver at the origin and send the gesture to a point inside it.
            using var target = new NativeDropTarget(desktop.DesktopHandle, new WindowBounds(-10, -10, 150, 110));
            var scale = new Scale(desktop.Client(owner).Dpi);
            const int firstRow = 173;
            const int rowPitch = 31;
            int rowX = scale.Pixels(116);
            Region Cell(int row) => new Region(scale.Pixels(248), scale.Pixels(168 + row * rowPitch),
                scale.Pixels(34), scale.Pixels(12));
            bool Selected(VisualFrame frame, int row) => Cell(row).Count(frame, DraculaSelected, 12) > Cell(row).Area / 2;
            var transfers = new List<string[]>();
            for (int attempt = 0; attempt < 2; attempt++)
            {
                if (attempt != 0)
                {
                    // Break the first drag's click sequence by clearing the selection elsewhere.
                    desktop.Click(owner, scale.Pixels(350), scale.Pixels(270));
                    WaitForFrame(owner, artifacts, "outbound-clear-after-drop", frame =>
                        !Selected(frame, 0) && !Selected(frame, 1) ? null : "A blank click did not clear the selection after OLE drop.");
                }
                desktop.Click(owner, rowX, scale.Pixels(firstRow));
                WaitForFrame(owner, artifacts, $"outbound-first-selection-{attempt}", frame =>
                    Selected(frame, 0) && !Selected(frame, 1) ? null : "The first fixture row was not selected.");
                desktop.ShiftClick(owner, rowX, scale.Pixels(firstRow + rowPitch));
                WaitForFrame(owner, artifacts, $"outbound-mixed-selection-{attempt}", frame =>
                    Selected(frame, 0) && Selected(frame, 1) ? null : "The mixed selection did not include both rows.");
                desktop.DragToNativeTarget(owner, rowX, scale.Pixels(firstRow), target, 20, 20,
                    outsideImmediately: attempt == 1);
                var delivered = target.Paths;
                if (target.DropError != null || delivered == null ||
                    !new HashSet<string>(new[] { folder, file }, StringComparer.OrdinalIgnoreCase).SetEquals(delivered)
                    || delivered.Length != 2 || target.DropCount != attempt + 1)
                    throw new InvalidOperationException("The external OLE target did not receive one mixed CF_HDROP payload. " + target.DropError);
                transfers.Add(delivered);
            }

            desktop.Click(owner, rowX, scale.Pixels(firstRow + rowPitch));
            WaitForFrame(owner, artifacts, "outbound-follow-up-selection", frame =>
                !Selected(frame, 0) && Selected(frame, 1) ? null : "The source did not resume ordinary selection after OLE drop.");
            if (!File.Exists(file) || !Directory.Exists(folder))
                throw new InvalidOperationException("The copy-only receiver altered one of the source items.");
            File.WriteAllText(Path.Combine(artifacts, "outbound-drops.json"), JsonSerializer.Serialize(transfers));
            RequireCleanExit(desktop);
        }

        private static void MarqueeSelection(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "marquee-folder")).FullName;
            for (int i = 0; i < 4; i++)
                File.WriteAllText(Path.Combine(root, $"sample-{i}.txt"), "Marquee fixture");
            using var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("marquee-folder");
            var scale = new Scale(desktop.Client(owner).Dpi);
            Region Cell(int index) => new Region(scale.Pixels(248), scale.Pixels(168 + index * 31), scale.Pixels(34), scale.Pixels(12));
            bool Selected(VisualFrame frame, int index) => Cell(index).Count(frame, DraculaSelected, 12) > Cell(index).Area / 2;
            WaitForWatchedListing(desktop);
            desktop.Drag(owner, scale.Pixels(290), scale.Pixels(327), scale.Pixels(30), scale.Pixels(212));
            WaitForFrame(owner, artifacts, "marquee-reverse", frame =>
                !Selected(frame, 0) && Selected(frame, 1) && Selected(frame, 2) && Selected(frame, 3)
                    ? null : "The reverse drag did not select the three intersected rows.");
            desktop.Drag(owner, scale.Pixels(226), scale.Pixels(323), scale.Pixels(55), scale.Pixels(165), () =>
            {
                var outline = new Region(scale.Pixels(61), scale.Pixels(165), scale.Pixels(200), scale.Pixels(2));
                WaitForFrame(owner, artifacts, "marquee-while-held", frame =>
                    Selected(frame, 0) && outline.Count(frame, DraculaAccent, 12) > scale.Pixels(100)
                        ? null : "The active rectangle was missing or did not update selection.");
                desktop.Key(owner, Escape);
                WaitForFrame(owner, artifacts, "marquee-cancel", frame =>
                    !Selected(frame, 0) && Selected(frame, 1) && Selected(frame, 2) && Selected(frame, 3)
                        ? null : "Escape did not restore the selection at the start of the gesture.");
            });
            RequireCleanExit(desktop);

            string scrolling = Directory.CreateDirectory(Path.Combine(artifacts, "scrolling")).FullName;
            string longList = Directory.CreateDirectory(Path.Combine(scrolling, "long-list")).FullName;
            File.WriteAllText(Path.Combine(longList, "000-" + new string('W', 65) + ".txt"), "First visible row");
            for (int i = 1; i <= 55; i++)
                File.WriteAllText(Path.Combine(longList, $"row-{i:000}.txt"), "Scrolling fixture");
            using var large = new PrivateDesktop(executable, longList, scrolling, DraculaSettings);
            IntPtr listOwner = large.WaitForWindow("long-list");
            WaitForWatchedListing(large);
            var listClient = large.Client(listOwner);
            var listScale = new Scale(listClient.Dpi);
            var leadingName = new Region(listScale.Pixels(185), listScale.Pixels(164), listScale.Pixels(150), listScale.Pixels(25));
            WaitForFrame(listOwner, scrolling, "before-edge-scroll", frame =>
                leadingName.Count(frame, DraculaInk, 25) > listScale.Pixels(70)
                    ? null : "The leading long name was not visible before scrolling.");
            large.Drag(listOwner, listScale.Pixels(4), listScale.Pixels(175),
                listScale.Pixels(110), listClient.Height - listScale.Pixels(35), () =>
                    WaitForFrame(listOwner, scrolling, "edge-autoscroll", frame =>
                        leadingName.Count(frame, DraculaInk, 25) < listScale.Pixels(8)
                            ? null : "Holding the rectangle near the lower edge did not move the list."));
            RequireCleanExit(large);
        }

        private static void ExplorerMigration(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "migration-root")).FullName;
            string existing = Directory.CreateDirectory(Path.Combine(root, "existing")).FullName;
            string pin = Directory.CreateDirectory(Path.Combine(root, "imported-pin")).FullName;
            string frequent = Directory.CreateDirectory(Path.Combine(root, "frequent-only")).FullName;
            string unknown = Directory.CreateDirectory(Path.Combine(root, "unknown-pin")).FullName;
            var flags = new {
                show_extensions = true, show_hidden = true, show_system = false,
                checkboxes = true, double_click = false, show_recents = false, startup = "this_pc",
            };
            var candidates = new[] {
                new { pinned = (bool?)true, path = existing },
                new { pinned = (bool?)true, path = pin },
                new { pinned = (bool?)false, path = frequent },
                new { pinned = (bool?)null, path = unknown },
            };
            const string fixtureVariable = "ALTOVE_EXPLORER_MIGRATION_FIXTURE";
            string fixture = JsonSerializer.Serialize(new { options = flags, candidates });
            string? oldFixture = Environment.GetEnvironmentVariable(fixtureVariable);
            Environment.SetEnvironmentVariable(fixtureVariable, fixture);

            string Seed(string? lastVersion = null, bool never = false) => JsonSerializer.Serialize(new {
                version = 1, theme = "dracula", sidebar = true, right_drag_window = true,
                explorer_navigation = true,
                explorer_migration = new { last_version = lastVersion, never_show = never },
                quick_access = new {
                    next_id = 3,
                    entries = new[] { new {
                        id = 1, kind = "group", name = "Altove pins",
                        children = new[] { new { id = 2, kind = "folder", path = existing.Select(unit => (int)unit).ToArray() } },
                    } },
                },
            });

            (int Left, int Right, int Top, int Bottom, Scale Scale) DialogBounds(PrivateDesktop desktop, IntPtr owner)
            {
                var client = desktop.Client(owner);
                var scale = new Scale(client.Dpi);
                int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(650)) / 2);
                int top = Math.Max(scale.Pixels(16), (client.Height - scale.Pixels(488)) / 2);
                return (left, client.Width - left, top, client.Height - top, scale);
            }

            void ExpectDialog(PrivateDesktop desktop, IntPtr owner, string directory, string name, bool visible)
            {
                var (left, _, top, _, scale) = DialogBounds(desktop, owner);
                var heading = new Region(left + scale.Pixels(17), top + scale.Pixels(15), scale.Pixels(230), scale.Pixels(25));
                var edge = new Region(left - scale.Pixels(1), top + scale.Pixels(39), scale.Pixels(4), scale.Pixels(32));
                WaitForFrame(owner, directory, name, frame =>
                    (heading.Count(frame, DraculaInk, 26) > scale.Pixels(60)
                    && edge.Count(frame, DraculaBorder, 9) > scale.Pixels(12)) == visible
                        ? null : "The Explorer migration dialog visibility did not match its launch policy.");
            }

            string? Version(PrivateDesktop desktop)
            {
                using var parsed = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                return parsed.RootElement.GetProperty("explorer_migration").GetProperty("last_version").GetString();
            }

            try
            {
                string first = Path.Combine(artifacts, "first");
                string skipped;
                using (var desktop = new PrivateDesktop(executable, root, first, Seed(), allowExplorerMigration: true))
                {
                    IntPtr owner = desktop.WaitForWindow("migration-root");
                    WaitForWatchedListing(desktop);
                    ExpectDialog(desktop, owner, first, "first-launch", true);
                    desktop.Key(owner, Escape);
                    ExpectDialog(desktop, owner, first, "plain-dismiss", false);
                    RequireCleanExit(desktop);
                    skipped = ReadShared(desktop.PreferencesPath);
                    if (Version(desktop) != null)
                        throw new InvalidOperationException("Plain skip suppressed the next launch.");
                }

                string again = Path.Combine(artifacts, "again");
                string? currentVersion;
                using (var desktop = new PrivateDesktop(executable, root, again, skipped, allowExplorerMigration: true))
                {
                    IntPtr owner = desktop.WaitForWindow("migration-root");
                    ExpectDialog(desktop, owner, again, "shown-after-skip", true);
                    var (left, _, _, bottom, scale) = DialogBounds(desktop, owner);
                    desktop.Click(owner, left + scale.Pixels(50), bottom - scale.Pixels(65));
                    desktop.Key(owner, Escape);
                    ExpectDialog(desktop, owner, again, "until-update-dismiss", false);
                    RequireCleanExit(desktop);
                    currentVersion = Version(desktop);
                    if (String.IsNullOrEmpty(currentVersion))
                        throw new InvalidOperationException("Until update did not store this version.");
                }

                string same = Path.Combine(artifacts, "same");
                using (var desktop = new PrivateDesktop(executable, root, same, Seed(currentVersion), allowExplorerMigration: true))
                {
                    IntPtr owner = desktop.WaitForWindow("migration-root");
                    WaitForWatchedListing(desktop);
                    ExpectDialog(desktop, owner, same, "same-version-suppressed", false);
                    RequireCleanExit(desktop);
                }

                string updated = Path.Combine(artifacts, "updated");
                using (var desktop = new PrivateDesktop(executable, root, updated, Seed("0.0.0"), allowExplorerMigration: true))
                {
                    IntPtr owner = desktop.WaitForWindow("migration-root");
                    ExpectDialog(desktop, owner, updated, "new-version-offered", true);
                    desktop.Key(owner, Escape);
                    RequireCleanExit(desktop);
                }

                string manual = Path.Combine(artifacts, "manual");
                using (var desktop = new PrivateDesktop(executable, root, manual, Seed("0.0.0", never: true), allowExplorerMigration: true))
                {
                    IntPtr owner = desktop.WaitForWindow("migration-root");
                    WaitForWatchedListing(desktop);
                    ExpectDialog(desktop, owner, manual, "never-suppresses-update", false);
                    var client = desktop.Client(owner);
                    var scale = new Scale(client.Dpi);
                    desktop.Click(owner, client.Width - scale.Pixels(28), scale.Pixels(108));
                    int sheetLeft = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
                    int sheetTop = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                        (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
                    var settingsTitle = new Region(sheetLeft + scale.Pixels(10), sheetTop + scale.Pixels(8), scale.Pixels(62), scale.Pixels(32));
                    WaitForFrame(owner, manual, "settings", frame => settingsTitle.Count(frame, DraculaInk, 25) > 10
                        ? null : "Settings did not open.");
                    desktop.Click(owner, sheetLeft + scale.Pixels(52), sheetTop + scale.Pixels(261));
                    var launch = new Region(sheetLeft + scale.Pixels(160), sheetTop + scale.Pixels(115), scale.Pixels(175), scale.Pixels(26));
                    WaitForFrame(owner, manual, "launcher", frame => launch.Count(frame, DraculaInk, 25) > scale.Pixels(40)
                        ? null : "The manual transfer launcher did not render.");
                    desktop.Click(owner, sheetLeft + scale.Pixels(220), sheetTop + scale.Pixels(127));
                    ExpectDialog(desktop, owner, manual, "manual-offer", true);
                    var (left, right, top, bottom, scaleDialog) = DialogBounds(desktop, owner);
                    var rows = new Region(left + scaleDialog.Pixels(48), top + scaleDialog.Pixels(90),
                        scaleDialog.Pixels(160), scaleDialog.Pixels(130));
                    var pinCaption = new Region(left + scaleDialog.Pixels(48), top + scaleDialog.Pixels(341),
                        scaleDialog.Pixels(150), scaleDialog.Pixels(21));
                    WaitForFrame(owner, manual, "preview", frame =>
                        rows.Count(frame, DraculaInk, 25) > scaleDialog.Pixels(100)
                        && pinCaption.Count(frame, DraculaMuted, 28) > scaleDialog.Pixels(20)
                            ? null : "The setting differences and pin name did not render in the preview.");
                    desktop.Click(owner, right - scaleDialog.Pixels(65), bottom - scaleDialog.Pixels(30));
                    WaitForState(() => ReadPinned(desktop.PreferencesPath, pin, null) == 1,
                        "The selected Explorer pin was not merged.");
                    ExpectDialog(desktop, owner, manual, "applied", false);
                    RequireCleanExit(desktop);
                    using var saved = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                    var values = saved.RootElement;
                    if (!values.GetProperty("show_extensions").GetBoolean()
                        || !values.GetProperty("show_hidden").GetBoolean()
                        || !values.GetProperty("checkboxes").GetBoolean()
                        || values.GetProperty("show_recents").GetBoolean()
                        || values.GetProperty("startup").GetString() != "this_pc"
                        || values.GetProperty("file_open_click").GetString() != "single"
                        || values.GetProperty("folder_open_click").GetString() != "single"
                        || values.GetProperty("theme").GetString() != "dracula"
                        || !values.GetProperty("right_drag_window").GetBoolean()
                        || !values.GetProperty("explorer_migration").GetProperty("never_show").GetBoolean()
                        || ReadPinned(desktop.PreferencesPath, existing, 1) != 1
                        || ReadPinned(desktop.PreferencesPath, existing, null) != 0
                        || ReadPinned(desktop.PreferencesPath, frequent, null) != 0
                        || ReadPinned(desktop.PreferencesPath, unknown, null) != 0)
                        throw new InvalidOperationException("Migration scope or pin filtering was not preserved.");
                }
            }
            finally
            {
                Environment.SetEnvironmentVariable(fixtureVariable, oldFixture);
            }
        }

        private static void SettingsFolderPicker(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "picker-root")).FullName;
            string folder = Directory.CreateDirectory(Path.Combine(root, "01-picker-child-文書")).FullName;
            string file = Path.Combine(root, "02-picker-rejected.txt");
            File.WriteAllText(file, "Folder picker fixture");
            string settings = DraculaSettings[..^1] + ",\"quick_access\":{\"entries\":[],\"next_id\":1}}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("picker-root");
            WaitForWatchedListing(desktop);
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
            int pickerLeft = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(620)) / 2);
            int pickerTop = Math.Max(scale.Pixels(16), (client.Height - scale.Pixels(440)) / 2);
            int pickerRight = client.Width - pickerLeft;
            int pickerBottom = client.Height - pickerTop;
            int addX = pickerRight - scale.Pixels(91);
            int addY = pickerBottom - scale.Pixels(31);
            var header = new Region(pickerLeft + scale.Pixels(17), pickerTop + scale.Pixels(13),
                scale.Pixels(230), scale.Pixels(30));
            var edge = new Region(pickerLeft, pickerTop + scale.Pixels(42), scale.Pixels(2), scale.Pixels(65));
            var addBorder = new Region(addX - scale.Pixels(35), addY - scale.Pixels(16),
                scale.Pixels(70), scale.Pixels(32));
            var message = new Region(pickerLeft + scale.Pixels(17), addY - scale.Pixels(17),
                scale.Pixels(180), scale.Pixels(34));
            bool Picker(VisualFrame frame) => header.Count(frame, DraculaInk, 25) > scale.Pixels(70)
                && edge.Count(frame, DraculaBorder, 12) > scale.Pixels(45);
            bool AddEnabled(VisualFrame frame) => addBorder.Count(frame, DraculaAccent, 12) > scale.Pixels(25);

            desktop.Click(owner, client.Width - scale.Pixels(28), scale.Pixels(108));
            WaitForFrame(owner, artifacts, "picker-settings-before", frame =>
                new Region(left + scale.Pixels(10), top + scale.Pixels(8), scale.Pixels(62), scale.Pixels(32))
                    .Count(frame, DraculaInk, 25) > 10 ? null : "Settings did not open.");
            desktop.TypeText(owner, "クイックアクセス ショートカット");
            var launcher = new Region(left + scale.Pixels(170), top + scale.Pixels(96),
                scale.Pixels(127), scale.Pixels(34));
            VisualFrame ready = WaitForFrame(owner, artifacts, "picker-launcher", frame =>
                launcher.FindFirstRow(frame, DraculaInk) >= 0 ? null : "The folder picker launcher was not drawn.");
            desktop.Click(owner, left + scale.Pixels(228), launcher.FindFirstRow(ready, DraculaInk) + scale.Pixels(4));
            WaitForFrame(owner, artifacts, "picker-open", frame => Picker(frame) && AddEnabled(frame)
                ? null : "The app-owned picker did not open at the current folder.");
            int firstRowY = pickerTop + scale.Pixels(99);
            var firstRow = new Region(pickerLeft + scale.Pixels(43), firstRowY,
                scale.Pixels(180), scale.Pixels(24));
            var secondRow = new Region(pickerLeft + scale.Pixels(43), firstRowY + scale.Pixels(29),
                scale.Pixels(180), scale.Pixels(24));
            WaitForFrame(owner, artifacts, "picker-directories-only", frame =>
                firstRow.Count(frame, DraculaInk, 25) > scale.Pixels(32)
                && secondRow.Count(frame, DraculaInk, 25) < scale.Pixels(10)
                    ? null : "The picker did not show exactly the fixture directory.");

            desktop.TypeText(owner, file);
            desktop.Key(owner, 0x0d);
            WaitForFrame(owner, artifacts, "picker-reject-file", frame =>
                Picker(frame) && !AddEnabled(frame) && message.Count(frame, DraculaMuted, 25) > scale.Pixels(35)
                    ? null : "A typed file did not show an inline error and disable Add.");
            if (ReadPinned(desktop.PreferencesPath, file, null) != 0)
                throw new InvalidOperationException("A file was added to Quick Access.");
            desktop.Key(owner, Escape);
            WaitForFrame(owner, artifacts, "picker-cancelled", frame => !Picker(frame)
                && launcher.FindFirstRow(frame, DraculaInk) >= 0
                    ? null : "Escape did not return to the settings launcher.");
            desktop.Key(owner, 0x0d); // Focus returned to the launcher.
            WaitForFrame(owner, artifacts, "picker-reopened", frame => Picker(frame) && AddEnabled(frame)
                ? null : "The restored launcher could not be activated with Enter.");

            desktop.Click(owner, pickerLeft + scale.Pixels(105), firstRowY + scale.Pixels(10));
            desktop.Key(owner, 0x0d); // The selected directory opens inside the picker.
            WaitForFrame(owner, artifacts, "picker-child-open", frame => Picker(frame) && AddEnabled(frame)
                && firstRow.Count(frame, DraculaInk, 25) < scale.Pixels(10)
                    ? null : "Enter on the folder row did not open the empty child directory.");
            desktop.Click(owner, addX, addY);
            WaitForState(() => ReadPinned(desktop.PreferencesPath, folder, null) == 1,
                "Choosing the folder did not persist it in Quick Access.");
            WaitForFrame(owner, artifacts, "picker-added", frame => !Picker(frame)
                ? null : "Adding the folder did not return to settings.");

            desktop.Key(owner, 0x0d);
            WaitForFrame(owner, artifacts, "picker-duplicate-open", frame => Picker(frame) && AddEnabled(frame)
                ? null : "The picker did not reopen after adding a folder.");
            desktop.TypeText(owner, folder);
            desktop.Key(owner, 0x0d);
            WaitForFrame(owner, artifacts, "picker-duplicate-ready", frame => Picker(frame) && AddEnabled(frame)
                && firstRow.Count(frame, DraculaInk, 25) < scale.Pixels(10)
                    ? null : "A manually entered folder path did not become selectable.");
            desktop.Click(owner, addX, addY);
            WaitForFrame(owner, artifacts, "picker-duplicate", frame => Picker(frame)
                && message.Count(frame, DraculaMuted, 25) > scale.Pixels(35)
                    ? null : "A duplicate folder did not produce an inline message.");
            if (ReadPinned(desktop.PreferencesPath, folder, null) != 1)
                throw new InvalidOperationException("The duplicate folder was persisted.");
            desktop.Key(owner, Escape);
            RequireCleanExit(desktop);
        }

        private static void SearchIndexMemory(string executable, string artifacts)
        {
            const string folderName = "search-index-memory";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, folderName)).FullName;

            string CheckMemorySetting(string output, string settings, string query, int expected, int? change)
            {
                using var desktop = new PrivateDesktop(executable, root, output, settings);
                IntPtr window = desktop.WaitForWindow(folderName);
                WaitForWatchedListing(desktop);
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
                int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                    (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
                var header = new Region(left + scale.Pixels(12), top + scale.Pixels(8),
                    scale.Pixels(62), scale.Pixels(32));
                var unlimitedPreset = new Region(left + scale.Pixels(162), top + scale.Pixels(110),
                    scale.Pixels(42), scale.Pixels(100));
                var finitePreset = new Region(left + scale.Pixels(236), top + scale.Pixels(110),
                    scale.Pixels(36), scale.Pixels(100));

                VisualFrame VerifyPreset(string capture, int mib)
                {
                    Region selected = mib == 0 ? unlimitedPreset : finitePreset;
                    Region unselected = mib == 0 ? finitePreset : unlimitedPreset;
                    return WaitForFrame(window, output, capture, frame =>
                        selected.FindFirstRow(frame, DraculaSelected) >= 0
                        && unselected.FindFirstRow(frame, DraculaSelected) < 0
                            ? null : "The expected search-index memory preset was not selected.");
                }

                desktop.Click(window, client.Width - scale.Pixels(28), scale.Pixels(108));
                WaitForFrame(window, output, "memory-settings-open", frame =>
                    header.Count(frame, DraculaInk, 25) > scale.Pixels(10) ? null : "Settings did not open.");
                desktop.TypeText(window, query);
                VisualFrame filtered = VerifyPreset("memory-setting-filtered", expected);
                if (change is int mib)
                {
                    Region current = expected == 0 ? unlimitedPreset : finitePreset;
                    int row = current.FindFirstRow(filtered, DraculaSelected);
                    int targetX = left + scale.Pixels(mib == 0 ? 180 : 253);
                    desktop.Click(window, targetX, row + scale.Pixels(8));
                    desktop.MovePointer(window, left + scale.Pixels(350), top + scale.Pixels(250));
                    VerifyPreset("memory-setting-changed", mib);
                }
                int savedMib = change ?? expected;
                WaitForState(() =>
                {
                    using var prefs = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                    return prefs.RootElement.TryGetProperty("search_index_memory_mib", out var memory)
                        && memory.GetInt32() == savedMib;
                }, $"The search-index memory preference did not persist {savedMib} MiB.");
                RequireCleanExit(desktop);
                return ReadShared(desktop.PreferencesPath);
            }

            string finite = CheckMemorySetting(artifacts, DraculaSettings, "メモリ", expected: 0, change: 180);
            string finiteProfile = Directory.CreateDirectory(Path.Combine(artifacts, "reopened-finite")).FullName;
            string unlimited = CheckMemorySetting(finiteProfile, finite, "memory budget", expected: 180, change: 0);
            string unlimitedProfile = Directory.CreateDirectory(Path.Combine(artifacts, "reopened-unlimited")).FullName;
            CheckMemorySetting(unlimitedProfile, unlimited, "unlimited", expected: 0, change: null);
        }

        private static void SearchBackend(string executable, string artifacts)
        {
            if (IsUserAnAdmin())
                throw new InvalidOperationException("Run the SearchBackend fallback scenario with a standard Windows token.");

            const string folderName = "search-backend";
            const string query = "mftmatch.txt";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, folderName)).FullName;
            string child = Directory.CreateDirectory(Path.Combine(root, "child")).FullName;
            File.WriteAllText(Path.Combine(child, query), "Exact nested match");
            File.WriteAllText(Path.Combine(root, query + "9"), "Substring match");
            string settings = DraculaSettings[..^1]
                + ",\"search_backend\":\"mft\",\"search_index_disk_gib\":0,\"show_extensions\":true}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings,
                extraEnvironment: new Dictionary<string, string> { ["ALTOVE_TEST_DENY_MFT_UAC"] = "1" });

            bool DirectoryModeWasSaved()
            {
                using var saved = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                return saved.RootElement.TryGetProperty("search_backend", out var mode)
                    && mode.GetString() == "directory";
            }

            VisualFrame VerifyNestedSearch(IntPtr window, string capture)
            {
                WaitForWatchedListing(desktop);
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                desktop.Click(window, client.Width - scale.Pixels(24), scale.Pixels(70));
                desktop.Chord(window, ConsoleModifiers.Control, 'F');
                desktop.TypeText(window, query);
                WaitForState(() =>
                {
                    string log = desktop.ReadStandardError();
                    return log.Contains("altove_perf search_catalogue_enumeration ")
                        && SearchFrame.Matches(log).Any(frame => frame.Groups[1].Value == "final"
                            && frame.Groups[3].Value == "2");
                }, "Directory enumeration did not return both the exact and substring match.");
                var first = new Region(scale.Pixels(29), scale.Pixels(163), scale.Pixels(106), scale.Pixels(23));
                var second = new Region(scale.Pixels(29), scale.Pixels(194), scale.Pixels(106), scale.Pixels(23));
                return WaitForFrame(window, artifacts, capture, frame =>
                    first.Count(frame, DraculaInk, 32) >= scale.Pixels(10)
                    && second.Count(frame, DraculaInk, 32) >= scale.Pixels(10)
                        ? null : "The completed search did not display both matches.");
            }

            void VerifyDirectoryMode(IntPtr window, string capture, bool requestMft)
            {
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
                int right = client.Width - left;
                int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                    (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
                var header = new Region(left + scale.Pixels(12), top + scale.Pixels(8),
                    scale.Pixels(62), scale.Pixels(32));
                var choices = new Region(right - scale.Pixels(235), top + scale.Pixels(90),
                    scale.Pixels(205), scale.Pixels(100));
                int ModeRow(VisualFrame frame) => choices.FindFirstRow(frame, DraculaSelected);
                bool DirectorySelected(VisualFrame frame)
                {
                    int row = ModeRow(frame);
                    if (row < 0)
                        return false;
                    var rightButton = new Region(right - scale.Pixels(42), row + scale.Pixels(8),
                        scale.Pixels(10), scale.Pixels(8));
                    return rightButton.Count(frame, DraculaSelected, 8) < rightButton.Area / 2;
                }

                desktop.Click(window, client.Width - scale.Pixels(28), scale.Pixels(108));
                WaitForFrame(window, artifacts, capture + "-settings", frame =>
                    header.Count(frame, DraculaInk, 25) > scale.Pixels(10) ? null : "Settings did not open.");
                desktop.TypeText(window, "MFT");
                VisualFrame before = WaitForFrame(window, artifacts, capture + "-filtered", frame =>
                    DirectorySelected(frame) ? null : "Directory enumeration was not highlighted.");
                if (requestMft)
                {
                    if (!desktop.ReadStandardError().Contains("altove_test mft_uac_denial_ready"))
                        throw new InvalidOperationException("Build Altove with ui-test-visuals for the UAC denial fixture.");
                    desktop.Click(window, right - scale.Pixels(54), ModeRow(before) + scale.Pixels(10));
                    desktop.MovePointer(window, left + scale.Pixels(350), top + scale.Pixels(250));
                    WaitForState(() => desktop.ReadStandardError().Contains("altove_test mft_uac_denial_applied"),
                        "The rejected MFT elevation did not return to directory enumeration.");
                    WaitForFrame(window, artifacts, capture + "-denied", frame =>
                        DirectorySelected(frame) ? null : "MFT was selected after the elevation request was denied.");
                }
                WaitForState(DirectoryModeWasSaved, "Directory enumeration was not persisted.");
            }

            IntPtr window = desktop.WaitForWindow(folderName);
            WaitForState(DirectoryModeWasSaved, "The stale MFT selection was not reset at startup.");
            VisualFrame directory = VerifyNestedSearch(window, "search-backend-directory-result");
            VerifyDirectoryMode(window, "search-backend-mft", requestMft: true);
            RequireCleanExit(desktop);
            desktop.RestartAfterExit(root);
            if (!DirectoryModeWasSaved())
                throw new InvalidOperationException("The restarted profile lost the directory enumeration setting.");
            window = desktop.WaitForWindow(folderName);
            VisualFrame fallback = VerifyNestedSearch(window, "search-backend-fallback-result");
            var displayScale = new Scale(desktop.Client(window).Dpi);
            var name = new Region(displayScale.Pixels(49), displayScale.Pixels(163),
                displayScale.Pixels(100), displayScale.Pixels(54));
            if (name.CountDifferent(fallback, directory, 24) > displayScale.Pixels(15))
                throw new InvalidOperationException("The fallback displayed different result names.");
            VerifyDirectoryMode(window, "search-backend-directory", requestMft: false);
            RequireCleanExit(desktop);
        }

        [DllImport("shell32.dll", ExactSpelling = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool IsUserAnAdmin();

        private static void KeyboardShortcuts(string executable, string artifacts)
        {
            const string folderName = "keys";
            string root = Directory.CreateDirectory(Path.Combine(artifacts, folderName)).FullName;
            const int keyT = 0x54;
            const int keyY = 0x59;

            bool BindingIsSaved(PrivateDesktop desktop, bool reset)
            {
                using var settings = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                if (!settings.RootElement.TryGetProperty("keyboard_shortcuts", out var shortcuts)
                    || !shortcuts.TryGetProperty("new_tab", out var binding))
                    return reset;
                return !reset && binding.EnumerateArray().Select(key => key.GetString())
                    .SequenceEqual(new[] { "ctrl-y" });
            }

            void CheckTabKeys(PrivateDesktop desktop, IntPtr window, string output, bool customized)
            {
                var scale = new Scale(desktop.Client(window).Dpi);
                var secondTab = new Region(scale.Pixels(170), scale.Pixels(7), scale.Pixels(100), scale.Pixels(5));
                desktop.Chord(window, ConsoleModifiers.Control, customized ? keyT : keyY);
                Thread.Sleep(200);
                WaitForFrame(window, output, "unassigned-key", frame =>
                    secondTab.Count(frame, DraculaAccent, 12) < scale.Pixels(25)
                        ? null : "The unassigned key still opened a tab.");
                desktop.Chord(window, ConsoleModifiers.Control, customized ? keyY : keyT);
                WaitForFrame(window, output, "assigned-key", frame =>
                    secondTab.Count(frame, DraculaAccent, 12) >= scale.Pixels(60)
                        ? null : "The assigned key did not open a tab.");
                desktop.Chord(window, ConsoleModifiers.Control, 0x57); // Ctrl+W
                WaitForFrame(window, output, "second-tab-closed", frame =>
                    secondTab.Count(frame, DraculaAccent, 12) < scale.Pixels(25)
                        ? null : "The second tab did not close.");
            }

            void SetBinding(PrivateDesktop desktop, IntPtr window, string output, bool reset)
            {
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
                int right = client.Width - left;
                int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16),
                    (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
                var header = new Region(left + scale.Pixels(12), top + scale.Pixels(8),
                    scale.Pixels(60), scale.Pixels(30));
                var dialogEdge = new Region(left - scale.Pixels(1), top + scale.Pixels(74),
                    scale.Pixels(3), scale.Pixels(55));
                var rowLabel = new Region(left + scale.Pixels(160), top + scale.Pixels(108),
                    scale.Pixels(110), scale.Pixels(40));
                var result = new Region(left + scale.Pixels(156), top + scale.Pixels(66),
                    right - left - scale.Pixels(184), scale.Pixels(85));

                desktop.Click(window, client.Width - scale.Pixels(28), scale.Pixels(108));
                VisualFrame settings = WaitForFrame(window, output, "shortcut-settings-open", frame =>
                    header.Count(frame, DraculaInk, 25) > scale.Pixels(10) ? null : "Settings did not open.");
                desktop.TypeText(window, reset ? "新しいタブ Ctrl+Y" : "新しいタブ Ctrl+T");
                VisualFrame filtered = WaitForFrame(window, output, "shortcut-settings-filtered", frame =>
                    rowLabel.FindFirstRow(frame, DraculaInk) >= 0 && result.CountDifferent(frame, settings, 12) > 100
                        ? null : "Settings search did not show the new-tab shortcut.");
                int y = rowLabel.FindFirstRow(filtered, DraculaInk) + scale.Pixels(6);
                desktop.Click(window, right - scale.Pixels(reset ? 60 : 125), y);
                if (!reset)
                {
                    VisualFrame capture = WaitForFrame(window, output, "shortcut-key-capture", frame =>
                        result.CountDifferent(frame, filtered, 15) >= scale.Pixels(70)
                            ? null : "The existing binding did not enter capture mode.");
                    desktop.Chord(window, ConsoleModifiers.Control, 0x4e); // Ctrl+N is assigned to New Window.
                    var error = new Region(left + scale.Pixels(160), y + scale.Pixels(15),
                        scale.Pixels(340), scale.Pixels(38));
                    WaitForFrame(window, output, "shortcut-conflict", frame =>
                        error.CountDifferent(frame, capture, 15) >= scale.Pixels(45)
                            && error.Count(frame, DraculaMuted, 25) >= scale.Pixels(35)
                            ? null : "A conflicting shortcut did not show a validation message.");
                    if (!BindingIsSaved(desktop, reset: true) || desktop.ExplorerWindows().Count != 1)
                        throw new InvalidOperationException("A conflicting shortcut changed the assignment or opened a window.");
                    desktop.Chord(window, ConsoleModifiers.Control, keyY);
                }
                WaitForState(() => BindingIsSaved(desktop, reset),
                    reset ? "Reset did not clear the new-tab override." : "The new binding was not saved.");

                desktop.Click(window, right - scale.Pixels(45), top + scale.Pixels(26));
                WaitForFrame(window, output, "shortcut-settings-closed", frame =>
                    dialogEdge.Count(frame, DraculaBorder, 12) < scale.Pixels(20) ? null : "Settings did not close.");
            }

            string persisted;
            using (var desktop = new PrivateDesktop(executable, root, artifacts, DraculaSettings))
            {
                IntPtr window = desktop.WaitForWindow(folderName);
                WaitForWatchedListing(desktop);
                SetBinding(desktop, window, artifacts, reset: false);
                string remapped = Directory.CreateDirectory(Path.Combine(artifacts, "remapped")).FullName;
                CheckTabKeys(desktop, window, remapped, customized: true);
                RequireCleanExit(desktop);
                persisted = ReadShared(desktop.PreferencesPath);
            }

            string reopened = Directory.CreateDirectory(Path.Combine(artifacts, "reopened")).FullName;
            using var restarted = new PrivateDesktop(executable, root, reopened, persisted);
            IntPtr owner = restarted.WaitForWindow(folderName);
            WaitForWatchedListing(restarted);
            CheckTabKeys(restarted, owner, reopened, customized: true);
            string restored = Directory.CreateDirectory(Path.Combine(artifacts, "restored")).FullName;
            SetBinding(restarted, owner, restored, reset: true);
            CheckTabKeys(restarted, owner, restored, customized: false);
            RequireCleanExit(restarted);
        }

        private static void MenuEditing(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "menu-editing")).FullName;
            string settings = DraculaSettings[..^1] + ",\"context_layouts\":{\"altove_selection\":["
                + "{\"key\":{\"altove\":\"menu:open\"},\"visible\":true},"
                + "{\"key\":{\"separator\":27},\"visible\":true},"
                + "{\"key\":{\"altove\":\"menu:copy\"},\"visible\":true}]}}";
            using var desktop = new PrivateDesktop(executable, root, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("menu-editing");
            var client = desktop.Client(owner);
            var scale = new Scale(client.Dpi);
            int left = Math.Max(scale.Pixels(16), (client.Width - scale.Pixels(840)) / 2);
            int top = scale.Pixels(TabRowHeight) + Math.Max(scale.Pixels(16), (client.Height - scale.Pixels(TabRowHeight) - scale.Pixels(650)) / 2);
            desktop.Click(owner, client.Width - scale.Pixels(28), scale.Pixels(108));
            var title = new Region(left + scale.Pixels(10), top + scale.Pixels(8), scale.Pixels(62), scale.Pixels(32));
            WaitForFrame(owner, artifacts, "settings-open", frame => title.Count(frame, DraculaInk, 25) > 10 ? null : "Settings did not open.");
            desktop.TypeText(owner, "メニュー 項目 並べ替え");
            WaitForFrame(owner, artifacts, "menu-editor-before", frame =>
                new Region(left + scale.Pixels(160), top + scale.Pixels(205), scale.Pixels(200), scale.Pixels(120)).Count(frame, DraculaInk, 22) > 50
                    ? null : "The context menu editor did not render.");
            var insert = new Region(left + scale.Pixels(160), top + scale.Pixels(220), scale.Pixels(595), scale.Pixels(166));
            desktop.Drag(owner, left + scale.Pixels(181), top + scale.Pixels(267),
                left + scale.Pixels(390), top + scale.Pixels(361), () =>
                    WaitForFrame(owner, artifacts, "menu-editor-insertion", frame =>
                        insert.Count(frame, DraculaAccent, 10) > scale.Pixels(270)
                            ? null : "The drag destination did not show its insertion line."));
            bool HasOrder()
            {
                using var data = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                var rows = data.RootElement.GetProperty("context_layouts").GetProperty("altove_selection");
                return rows[0].GetProperty("key").TryGetProperty("separator", out _)
                    && rows[1].GetProperty("key").TryGetProperty("altove", out var copy) && copy.GetString() == "menu:copy"
                    && rows[2].GetProperty("key").TryGetProperty("altove", out var open) && open.GetString() == "menu:open";
            }
            WaitForState(HasOrder, "Dragging the first item after the third did not persist the order.");
            desktop.Click(owner, left + scale.Pixels(704), top + scale.Pixels(308));
            WaitForState(() =>
            {
                using var data = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                var copy = data.RootElement.GetProperty("context_layouts").GetProperty("altove_selection")[1];
                return copy.TryGetProperty("display_mode", out var value) && value.GetString() == "text_only";
            }, "The moved item's text-only control did not persist the mode in this layout.");
            RequireCleanExit(desktop);
        }

        private static void JapaneseInput(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "japanese-input")).FullName;
            const string name = "日本語🚲";
            Directory.CreateDirectory(Path.Combine(folder, name));
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr window = desktop.WaitForWindow("japanese-input");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");
            desktop.Click(window, client.Width - scale.Pixels(AddressEditButtonFromRight), scale.Pixels(70));
            var editField = new Region(scale.Pixels(265), scale.Pixels(55), scale.Pixels(435), scale.Pixels(30));
            var selected = WaitForFrame(window, artifacts, "ime-address-selected", frame =>
                editField.Count(frame, DraculaSelected) >= scale.Pixels(80)
                    ? null : "The address editor did not select the current path.");
            desktop.BeginComposition(window);
            desktop.Key(window, Escape);
            desktop.CancelComposition(window);
            Thread.Sleep(150);
            WaitForFrame(window, artifacts, "ime-cancelled", frame =>
                editField.Count(frame, DraculaSelected, 5) >= editField.Count(selected, DraculaSelected, 5) * 9 / 10
                    ? null : "IME Escape or a zero-length update removed the address selection.");
            desktop.TypeText(window, name);
            desktop.Key(window, 0x0d);
            if (desktop.WaitForWindow(name) != window)
                throw new InvalidOperationException("The UTF-16 address did not open in the original window.");
            RequireCleanExit(desktop);
        }

        private static void ExplorerMouse(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "mouse-root")).FullName;
            Directory.CreateDirectory(Path.Combine(folder, "mouse-child"));
            string settings = DraculaSettings.Insert(1, "\"file_open_click\":\"double\",\"folder_open_click\":\"single\",");
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("mouse-root");
            var scale = new Scale(desktop.Client(window).Dpi);
            int tabY = scale.Pixels(TabCenterY);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "Fixture folder listing was not ready.");

            WindowBounds start = desktop.Bounds(window);
            int dx = scale.Pixels(70);
            int dy = scale.Pixels(45);
            desktop.Drag(window, scale.Pixels(55), tabY, scale.Pixels(55) + dx, tabY + dy);
            WaitForState(() => desktop.Bounds(window) == (start with { X = start.X + dx, Y = start.Y + dy })
                && desktop.ExplorerWindows().Count == 1,
                "Dragging a sole tab did not move its original window by the cursor delta.");

            desktop.ControlWheel(window, scale.Pixels(330), scale.Pixels(325), 120);
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath), "\"layout\"\\s*:\\s*\"list\""),
                "Ctrl+wheel up did not switch Details to List.");
            desktop.ControlWheel(window, scale.Pixels(330), scale.Pixels(325), -120);
            WaitForState(() => Regex.Matches(ReadShared(desktop.PreferencesPath), "\"layout\"\\s*:\\s*\"details\"").Count >= 2,
                "Ctrl+wheel down did not restore Details in the folder preferences.");

            int rowX = scale.Pixels(120);
            int rowY = scale.Pixels(180);
            var firstRow = new Region(scale.Pixels(26), scale.Pixels(167), scale.Pixels(120), scale.Pixels(27));
            WaitForFrame(window, artifacts, "mouse-details", frame =>
                firstRow.Count(frame, DraculaInk, 24) > 16 ? null : "The folder row was not ready.");
            desktop.MiddleClick(window, rowX, rowY);
            var secondTab = new Region(scale.Pixels(165), scale.Pixels(7), scale.Pixels(105), scale.Pixels(5));
            WaitForFrame(window, artifacts, "mouse-background-tab", frame =>
                secondTab.Count(frame, DraculaBorder, 12) >= scale.Pixels(55)
                    ? null : "Middle-click did not open a background tab.");
            if (desktop.Title(window) != "mouse-root")
                throw new InvalidOperationException("Opening the background tab changed the active folder.");
            desktop.MiddleClick(window, scale.Pixels(220), tabY);
            WaitForFrame(window, artifacts, "mouse-tab-closed", frame =>
                secondTab.Count(frame, DraculaBorder, 12) < scale.Pixels(25)
                    ? null : "Middle-click did not close the folder tab.");
            desktop.Click(window, rowX, rowY);
            if (desktop.WaitForWindow("mouse-child") != window)
                throw new InvalidOperationException("A single folder click did not open it in the original tab.");
            RequireCleanExit(desktop);

            VerifyTabDrag(executable, Directory.CreateDirectory(Path.Combine(artifacts, "tab-drag")).FullName);
        }

        private static void VerifyTabDrag(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "drag-root")).FullName;
            string shortcut = Directory.CreateDirectory(Path.Combine(artifacts, "drag-target")).FullName;
            string storedPath = string.Join(",", shortcut.Select(unit => (int)unit));
            string settings = WorkspaceSettings[..^1]
                + ",\"quick_access\":{\"entries\":[{\"id\":8,\"kind\":\"group\",\"name\":\"Fixture group\","
                + "\"children\":[{\"id\":9,\"kind\":\"folder\",\"path\":[" + storedPath + "]}]}],\"next_id\":10}}";
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr source = desktop.WaitForWindow("drag-root");
            var scale = new Scale(desktop.Client(source).Dpi);
            var shortcutRows = new Region(scale.Pixels(41), scale.Pixels(296), scale.Pixels(139), scale.Pixels(73));
            var childRow = new Region(scale.Pixels(41), scale.Pixels(332), scale.Pixels(127), scale.Pixels(38));
            VisualFrame ready = WaitForFrame(source, artifacts, "shortcut-ready", frame =>
                childRow.FindFirstRow(frame, DraculaInk) >= 0 ? null : "The nested shortcut did not render.");
            desktop.MiddleClick(source, scale.Pixels(88), childRow.FindFirstRow(ready, DraculaInk) + scale.Pixels(4));
            int tabX = scale.Pixels(190);
            int tabY = scale.Pixels(TabCenterY);
            desktop.MovePointer(source, tabX, tabY);
            var secondTab = new Region(scale.Pixels(165), scale.Pixels(7), scale.Pixels(105), scale.Pixels(5));
            VisualFrame before = WaitForFrame(source, artifacts, "tab-drag-before", frame =>
            {
                if (secondTab.Count(frame, DraculaBorder, 12) < scale.Pixels(55))
                    return "The shortcut did not open a second tab.";
                return childRow.Count(frame, DraculaHover) < childRow.Area / 8
                    ? null : "The pointer still highlights the shortcut row.";
            });

            WindowBounds sourceBounds = desktop.Bounds(source);
            int previewX = scale.Pixels(540);
            int previewY = scale.Pixels(230);
            var preview = new Region(previewX - scale.Pixels(55), previewY - scale.Pixels(40),
                scale.Pixels(170), scale.Pixels(70));
            desktop.Drag(source, tabX, tabY, previewX, previewY, beforeRelease: () =>
                WaitForFrame(source, artifacts, "tab-drag-held", frame =>
                {
                    if (preview.CountDifferent(frame, before, 12) < scale.Pixels(80))
                        return "The held tab drag preview did not render.";
                    return shortcutRows.CountDifferent(frame, before, 12) <= 4
                        ? null : "The tab drag changed the height or position of the Quick Access rows.";
                }));

            var drop = desktop.ScreenCoordinates(source, previewX, previewY);
            WindowBounds work = desktop.WorkAreaAt(drop.X, drop.Y);
            IntPtr detached = desktop.WaitForWindow("drag-target");
            WindowBounds placed = desktop.Bounds(detached);
            WindowClient targetClient = desktop.Client(detached);
            var targetScale = new Scale(targetClient.Dpi);
            int expectedX = Math.Clamp(drop.X - targetScale.Pixels(24), work.X,
                Math.Max(work.X, work.X + work.Width - placed.Width));
            int expectedY = Math.Clamp(drop.Y - targetScale.Pixels(18), work.Y,
                Math.Max(work.Y, work.Y + work.Height - placed.Height));
            if (desktop.ExplorerWindows().Count != 2 || desktop.Bounds(source) != sourceBounds
                || Math.Abs(placed.X - expectedX) > 1 || Math.Abs(placed.Y - expectedY) > 1)
                throw new InvalidOperationException($"Tab detached inside the source at {placed}, expected origin ({expectedX}, {expectedY}) with the source unchanged.");
            desktop.ClickNonClient(detached, targetClient.Width - targetScale.Pixels(CaptionButtonWidth / 2),
                targetScale.Pixels(TabCenterY), WindowHit.Close);
            WaitForState(() => desktop.ExplorerWindows().Count == 1, "The detached window did not close.");
            RequireCleanExit(desktop);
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
            int bothX = dialogRight - scale.Pixels(314);
            int textX = dialogRight - scale.Pixels(127);
            int hiddenX = dialogRight - scale.Pixels(53);
            int pitch = scale.Pixels(30);
            int firstY = -1;
            var selectedColumn = new Region(dialogRight - scale.Pixels(250),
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
                return Enumerable.Range(0, 4).All(row => Selected(frame, iconX, firstY + row * pitch))
                    && Selected(frame, hiddenX, firstY + 4 * pitch)
                    ? null : "Toolbar defaults did not show icon-only actions and a hidden Browse button.";
            });

            desktop.Drag(window, bothX, firstY, textX, firstY + 2 * pitch, () =>
                WaitForFrame(window, artifacts, "item-display-during-drag", frame =>
                    Enumerable.Range(0, 3).All(row => Selected(frame, bothX, firstY + row * pitch))
                        ? null : "The drag did not keep using its starting display method."));
            WaitForState(() =>
            {
                string text = ReadShared(desktop.PreferencesPath);
                return HasMode(text, "back", "both") && HasMode(text, "forward", "both")
                    && HasMode(text, "parent", "both");
            }, "Dragging did not persist the first three explicit icon-and-label settings.");

            int refreshY = firstY + 3 * pitch;
            int chooseFolderY = firstY + 4 * pitch;
            desktop.MovePointer(window, textX, chooseFolderY);
            var releasedCell = Cell(textX, chooseFolderY);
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
            foreach (string mode in new[] { "altove_windows", "windows_themed" })
            {
                string caseDirectory = Directory.CreateDirectory(Path.Combine(artifacts, mode)).FullName;
                string settings = ThemedWindowsSettings.Replace("altove_windows", mode, StringComparison.Ordinal);
                using var desktop = new PrivateDesktop(executable, folder, caseDirectory, settings);
                IntPtr window = desktop.WaitForWindow("themed-folder");
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                WaitForWatchedListing(desktop);
                desktop.Click(window, client.Width - scale.Pixels(25), client.Height - scale.Pixels(36), right: true);
                IntPtr menu = WaitForThemedMenu(desktop, window);
                WaitForState(() => Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf themed_menu_rows [1-9]\d*"),
                    "The helper supplied no Windows menu items to the themed popup.");
                WaitForFrame(menu, caseDirectory, "themed-menu", frame =>
                {
                    var full = new Region(1, 1, frame.Width - 2, frame.Height - 2);
                    var labels = new Region(scale.Pixels(36), scale.Pixels(5), scale.Pixels(125),
                        frame.Height - scale.Pixels(10));
                    return full.Count(frame, DraculaSurface) > full.Area / 2 && labels.Count(frame, DraculaInk, 24) > 55
                        ? null : "The Windows menu was not drawn in Dracula.";
                });
                WindowBounds windowBounds = desktop.Bounds(window);
                WindowBounds menuBounds = desktop.Bounds(menu);
                if (menuBounds.X >= windowBounds.X && menuBounds.Y >= windowBounds.Y
                    && menuBounds.X + menuBounds.Width <= windowBounds.X + windowBounds.Width
                    && menuBounds.Y + menuBounds.Height <= windowBounds.Y + windowBounds.Height)
                    throw new InvalidOperationException("The owned context menu did not extend past its Explorer window.");
                if (desktop.FindNativeMenu() != IntPtr.Zero)
                    throw new InvalidOperationException("A classic popup opened instead of the themed popup.");
                desktop.Key(window, Escape);
                WaitForState(() => desktop.FindThemedMenu(window) == IntPtr.Zero, "Escape did not close the Windows menu.");
                RequireCleanExit(desktop);
            }
        }

        private static void MenuTiming(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "menu-timing")).FullName;
            string settings = ThemedWindowsSettings.Replace("altove_windows", "windows_themed", StringComparison.Ordinal);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("menu-timing");
            var scale = new Scale(desktop.Client(owner).Dpi);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf browse_sorted "),
                "The timing fixture did not finish its initial listing.");
            const int repetitions = 12;
            const string rowMarker = "altove_perf themed_menu_rows ";
            const string paintMarker = @"altove_perf menu_windows_(?:preview_)?paint ([\d.]+) \d+";
            using var measurements = new StreamWriter(Path.Combine(artifacts, "menu-timing.csv"));
            measurements.WriteLine("sample,helper_warm,first_visible_frame_ms,shell_rows_ms,first_windows_labels_ms");
            for (int sample = 1; sample <= repetitions; sample++)
            {
                Thread.Sleep(350); // Let the replacement helper park before the next sample.
                bool warm = sample % 2 == 0;
                if (!warm)
                    desktop.StopBackgroundHelpers();
                string previousLog = desktop.ReadStandardError();
                int before = Regex.Matches(previousLog, rowMarker).Count;
                int painted = Regex.Matches(previousLog, paintMarker).Count;
                var timer = Stopwatch.StartNew();
                desktop.Click(owner, scale.Pixels(340), scale.Pixels(225), right: true);
                IntPtr popup = WaitForThemedMenu(desktop, owner);
                double firstVisible = 0;
                WaitForFrame(popup, artifacts, $"timing-{sample:D2}", frame =>
                {
                    var fill = new Region(1, 1, frame.Width - 2, frame.Height - 2);
                    if (fill.Count(frame, DraculaSurface) < fill.Area / 3)
                        return "The themed frame has not painted yet.";
                    firstVisible = timer.Elapsed.TotalMilliseconds;
                    return null;
                });
                WaitForState(() => Regex.Matches(desktop.ReadStandardError(), rowMarker).Count > before,
                    "The timing fixture received no live Windows rows.");
                string log = desktop.ReadStandardError();
                if (log.Contains("altove_perf menu_popup_paint "))
                    WaitForState(() => Regex.Matches(desktop.ReadStandardError(), paintMarker).Count > painted,
                        "The timing menu did not paint Windows labels.");
                var metric = Regex.Matches(log,
                    @"altove_perf native_menu_themed_root ([\d.]+) ([01])");
                if (metric.Count != sample)
                    throw new InvalidOperationException("Expected one Shell timing sample per opening.");
                var latest = metric[^1];
                if ((latest.Groups[2].Value == "1") != warm)
                    throw new InvalidOperationException("The timing run did not exercise the requested helper state.");
                var renders = Regex.Matches(desktop.ReadStandardError(), paintMarker);
                string firstLabels = renders.Count > painted ? renders[painted].Groups[1].Value : latest.Groups[1].Value;
                measurements.WriteLine(FormattableString.Invariant(
                    $"{sample},{latest.Groups[2].Value},{firstVisible:F3},{latest.Groups[1].Value},{firstLabels}"));
                measurements.Flush();
                desktop.Key(owner, Escape);
                WaitForState(() => desktop.FindThemedMenu(owner) == IntPtr.Zero,
                    "The timing menu remained open after Escape.");
            }
            RequireCleanExit(desktop);
        }

        private static void MenuCascade(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "cascade-root")).FullName;
            using var desktop = new PrivateDesktop(executable, folder, artifacts, DraculaSettings);
            IntPtr owner = desktop.WaitForWindow("cascade-root");
            var scale = new Scale(desktop.Client(owner).Dpi);
            WaitForWatchedListing(desktop);
            desktop.Click(owner, scale.Pixels(350), scale.Pixels(185), right: true);
            IntPtr root = WaitForThemedMenu(desktop, owner);
            WaitForFrame(root, artifacts, "cascade-root", frame =>
                new Region(30, 6, frame.Width - 36, scale.Pixels(65)).Count(frame, DraculaInk, 24) > 24
                    ? null : "The three lead view categories did not render.");

            IntPtr Child()
            {
                IntPtr child = IntPtr.Zero;
                WaitForState(() =>
                {
                    var menus = desktop.ThemedMenus(owner);
                    child = menus.FirstOrDefault(window => window != root);
                    return menus.Count == 2 && menus.Contains(root) && child != IntPtr.Zero;
                }, "The child did not open alongside its parent.");
                return child;
            }

            desktop.MovePointer(root, scale.Pixels(72), scale.Pixels(18));
            IntPtr first = Child();
            var bounds = desktop.Bounds(root);
            var childBounds = desktop.Bounds(first);
            if (childBounds.X < bounds.X + bounds.Width - scale.Pixels(8)
                && childBounds.X + childBounds.Width > bounds.X + scale.Pixels(8))
                throw new InvalidOperationException("The submenu overlapped the parent instead of opening to its side.");
            VisualFrame firstFrame = WaitForFrame(first, artifacts, "cascade-view-hover", frame =>
                new Region(25, 6, frame.Width - 36, scale.Pixels(80)).Count(frame, DraculaInk, 24) > 25
                    ? null : "The child had no rendered options.");
            desktop.MovePointer(first, scale.Pixels(60), scale.Pixels(18));
            WaitForFrame(first, artifacts, "cascade-pointer-transfer", frame =>
                desktop.ThemedMenus(owner).Contains(root) && frame.Height == firstFrame.Height
                    ? null : "The child vanished when the pointer entered it.");

            desktop.Key(owner, 0x25); // Left closes only the child.
            WaitForState(() => desktop.ThemedMenus(owner).SequenceEqual(new[] { root }),
                "Left did not return to the parent menu.");
            desktop.Key(owner, 0x27); // Right reopens the focused branch.
            Child();
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).SequenceEqual(new[] { root }),
                "Escape did not close only the deepest menu.");
            desktop.MovePointer(root, scale.Pixels(72), scale.Pixels(44));
            IntPtr sibling = Child();
            WaitForFrame(sibling, artifacts, "cascade-sibling", frame =>
                frame.Height < firstFrame.Height ? null : "Hovering the sibling did not switch submenu contents.");
            desktop.Click(owner, scale.Pixels(510), scale.Pixels(550));
            WaitForState(() => desktop.ThemedMenus(owner).Count == 0,
                "Clicking outside the chain did not close all menus.");
            RequireCleanExit(desktop);

            VerifyWindowsCascade(executable, folder, Directory.CreateDirectory(Path.Combine(artifacts, "windows")).FullName);
        }

        private static void VerifyWindowsCascade(string executable, string folder, string artifacts)
        {
            string settings = ThemedWindowsSettings.Replace("altove_windows", "windows_themed", StringComparison.Ordinal);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr owner = desktop.WaitForWindow("cascade-root");
            var scale = new Scale(desktop.Client(owner).Dpi);
            WaitForWatchedListing(desktop);
            desktop.Click(owner, scale.Pixels(350), scale.Pixels(185), right: true);
            IntPtr root = WaitForThemedMenu(desktop, owner);
            WaitForState(() => Regex.IsMatch(desktop.ReadStandardError(), @"altove_perf themed_menu_rows [1-9]\d*"),
                "The Windows submenu fixture received no Shell rows.");
            int row = -1;
            WaitForFrame(root, artifacts, "windows-cascade-root", frame =>
            {
                // The Shell submenu chevrons occupy the rightmost fixed-width column.
                int firstInk = -1;
                for (int y = scale.Pixels(8); y < frame.Height - scale.Pixels(8); y++)
                {
                    var line = new Region(frame.Width - scale.Pixels(27), y, scale.Pixels(12), 1);
                    if (line.Count(frame, DraculaInk, 24) > 0)
                    {
                        if (firstInk < 0)
                            firstInk = y;
                    }
                    else if (firstInk >= 0)
                    {
                        if (y - firstInk >= scale.Pixels(4) && y - firstInk <= scale.Pixels(10))
                            row = (firstInk + y) / 2;
                        firstInk = -1;
                    }
                }
                return row >= 0 ? null : "The Windows root had no visible enabled submenu chevron.";
            });
            desktop.MovePointer(root, scale.Pixels(65), row);
            WaitForState(() => desktop.ReadStandardError().Contains("altove_perf native_menu_themed_submenu "),
                "Hovering the Windows row did not obtain a live Shell submenu.");
            IntPtr child = IntPtr.Zero;
            WaitForState(() =>
            {
                var menus = desktop.ThemedMenus(owner);
                child = menus.FirstOrDefault(window => window != root);
                return menus.Count == 2 && menus.Contains(root) && child != IntPtr.Zero;
            }, "The live Shell submenu did not keep its parent visible.");
            WaitForFrame(child, artifacts, "windows-cascade-child", frame =>
                new Region(28, 5, frame.Width - 35, frame.Height - 9).Count(frame, DraculaInk, 24) > 25
                    ? null : "The live Shell submenu labels were not rendered.");
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).SequenceEqual(new[] { root }),
                "Escape did not return from the live Shell submenu to its parent.");
            desktop.Key(owner, Escape);
            WaitForState(() => desktop.ThemedMenus(owner).Count == 0,
                "Escape did not close the Windows-themed parent.");
            RequireCleanExit(desktop);
        }

        private static void WaitForWatchedListing(PrivateDesktop desktop)
        {
            // Installing the watcher schedules a reconciliation listing before gestures are stable.
            WaitForState(() => Regex.Matches(desktop.ReadStandardError(), "altove_perf browse_sorted ").Count >= 2,
                "The fixture did not finish reconciling its initial listing.");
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
            var group = new Region(scale.Pixels(30), scale.Pixels(294), scale.Pixels(110), scale.Pixels(31));
            var label = new Region(scale.Pixels(40), scale.Pixels(331), scale.Pixels(140), scale.Pixels(37));
            VisualFrame expanded = WaitForFrame(window, artifacts, "quick-expanded", frame =>
                group.FindFirstRow(frame, DraculaInk) >= 0 && label.FindFirstRow(frame, DraculaInk) >= 0
                    ? null : "The nested shortcut did not render.");
            int groupY = group.FindFirstRow(expanded, DraculaInk) + scale.Pixels(4);
            desktop.Click(window, scale.Pixels(69), groupY);
            WaitForFrame(window, artifacts, "quick-collapsed", frame =>
                label.FindFirstRow(frame, DraculaInk) < 0 ? null : "Collapsing the group left the nested shortcut visible.");
            desktop.Click(window, scale.Pixels(69), groupY);
            VisualFrame reopened = WaitForFrame(window, artifacts, "quick-reopened", frame =>
                label.FindFirstRow(frame, DraculaInk) >= 0 ? null : "Expanding the group did not restore its shortcut.");
            desktop.Click(window, scale.Pixels(90), label.FindFirstRow(reopened, DraculaInk) + scale.Pixels(4));
            desktop.WaitForWindow("quick-access-target");
            RequireCleanExit(desktop);
        }

        private static void ColumnInsertion(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "column-insertion")).FullName;
            File.WriteAllText(Path.Combine(folder, "fixture.txt"), "Altove test");
            const string view = """
                ,"default_view":{"columns":[
                {"column":"name","width":380,"visible":true,"automatic":false},
                {"column":"modified","width":166,"visible":true,"automatic":false},
                {"column":"kind","width":125,"visible":true,"automatic":false}]}
                """;
            string settings = DraculaSettings.Insert(DraculaSettings.Length - 1, view);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("column-insertion");
            var scale = new Scale(desktop.Client(window).Dpi);
            int y = scale.Pixels(144);
            var leftEdge = new Region(scale.Pixels(7), scale.Pixels(132), scale.Pixels(6), scale.Pixels(24));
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

        private static void DetailsGrid(string executable, string artifacts)
        {
            string directory = Directory.CreateDirectory(Path.Combine(artifacts, "details-grid")).FullName;
            File.WriteAllText(Path.Combine(directory, "data.txt"), "Grid line fixture");
            const int halfBorder = 0x3f4253; // DraculaBorder at 50% alpha over DraculaSurface.
            const string columns = """
                ,"default_view":{"columns":[
                {"column":"modified","width":130,"visible":false,"automatic":false},
                {"column":"name","width":180,"visible":true,"automatic":false},
                {"column":"kind","width":100,"visible":true,"automatic":false},
                {"column":"size","width":90,"visible":true,"automatic":false},
                {"column":"created","width":130,"visible":false,"automatic":false}]}
                """;

            foreach (var (horizontalOpacity, verticalOpacity) in new[] { (0, 0), (50, 100), (100, 50) })
            {
                string run = Directory.CreateDirectory(Path.Combine(artifacts, $"grid-{horizontalOpacity}-{verticalOpacity}")).FullName;
                string appearance = $",\"appearance\":{{\"details_horizontal_border_opacity\":{horizontalOpacity},"
                    + $"\"details_vertical_border_opacity\":{verticalOpacity}}}";
                string settings = DraculaSettings[..^1] + columns + appearance + "}";
                using var desktop = new PrivateDesktop(executable, directory, run, settings);
                IntPtr owner = desktop.WaitForWindow("details-grid");
                WaitForWatchedListing(desktop);
                var scale = new Scale(desktop.Client(owner).Dpi);
                var header = new Region(scale.Pixels(184), scale.Pixels(133), scale.Pixels(6), scale.Pixels(24));
                var vertical = new Region(scale.Pixels(184), scale.Pixels(164), scale.Pixels(6), scale.Pixels(17));
                var hiddenColumnEdge = new Region(scale.Pixels(134), scale.Pixels(164), scale.Pixels(6), scale.Pixels(17));
                var horizontal = new Region(scale.Pixels(95), scale.Pixels(178), scale.Pixels(40), scale.Pixels(21));
                var filename = new Region(scale.Pixels(32), scale.Pixels(163), scale.Pixels(55), scale.Pixels(22));
                bool Stroke(VisualFrame frame, Region probe, int opacity, int length) => opacity switch
                {
                    0 => probe.Count(frame, DraculaBorder, 8) == 0 && probe.Count(frame, halfBorder, 8) == 0,
                    50 => probe.Count(frame, halfBorder, 8) >= scale.Pixels(length)
                        && probe.Count(frame, DraculaBorder, 8) < scale.Pixels(length),
                    _ => probe.Count(frame, DraculaBorder, 8) >= scale.Pixels(length),
                };
                WaitForFrame(owner, run, "grid-opacity", frame =>
                {
                    if (header.Count(frame, DraculaBorder, 8) < scale.Pixels(12)
                        || filename.Count(frame, DraculaInk, 32) < scale.Pixels(8))
                        return "The Details header and fixture row did not render.";
                    if (!Stroke(frame, horizontal, horizontalOpacity, 30))
                        return $"The row border did not render at {horizontalOpacity}% opacity.";
                    if (!Stroke(frame, vertical, verticalOpacity, 12) || !Stroke(frame, hiddenColumnEdge, 0, 12))
                        return $"The {verticalOpacity}% column border did not align with the visible header boundary.";
                    return null;
                });
                if (horizontalOpacity == 100)
                {
                    desktop.Click(owner, scale.Pixels(100), scale.Pixels(174));
                    var selected = new Region(scale.Pixels(95), scale.Pixels(164), scale.Pixels(40), scale.Pixels(17));
                    WaitForFrame(owner, run, "grid-selected-row", frame =>
                        selected.Count(frame, DraculaSelected, 8) >= selected.Area / 2
                            && horizontal.Count(frame, DraculaBorder, 8) >= scale.Pixels(30)
                            ? null : "Grid lines interfered with row selection or disappeared when the row was selected.");
                }
                RequireCleanExit(desktop);
            }
        }

        private static void DetailsColumns(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "details-columns")).FullName;
            File.WriteAllText(Path.Combine(root, "short.txt"), "Column width fixture");
            const string view = """
                ,"default_view":{"columns":[
                {"column":"name","width":180,"visible":true,"automatic":false},
                {"column":"modified","width":130,"visible":true,"automatic":false},
                {"column":"kind","width":100,"visible":true,"automatic":false},
                {"column":"size","width":90,"visible":true,"automatic":false},
                {"column":"created","width":130,"visible":false,"automatic":false}]}
                """;
            string initial = DraculaSettings.Insert(DraculaSettings.Length - 1, view);

            static JsonElement SavedColumn(PrivateDesktop desktop, string name)
            {
                using var settings = JsonDocument.Parse(ReadShared(desktop.PreferencesPath));
                var root = settings.RootElement;
                var view = root.TryGetProperty("folder_views", out var folders) && folders.GetArrayLength() > 0
                    ? folders[0].GetProperty("view")
                    : root.GetProperty("default_view");
                return view.GetProperty("columns").EnumerateArray()
                    .Single(column => column.GetProperty("column").GetString() == name).Clone();
            }

            static Region Edge(Scale scale, int x) =>
                new Region(scale.Pixels(x - 3), scale.Pixels(133), scale.Pixels(5), scale.Pixels(24));

            string manual;
            using (var desktop = new PrivateDesktop(executable, root, artifacts, initial))
            {
                IntPtr owner = desktop.WaitForWindow("details-columns");
                WaitForWatchedListing(desktop);
                var scale = new Scale(desktop.Client(owner).Dpi);
                WaitForFrame(owner, artifacts, "manual-default-edge", frame =>
                    Edge(scale, 188).Count(frame, DraculaBorder, 8) >= scale.Pixels(12)
                        ? null : "The original name-column border did not render.");
                desktop.Click(owner, scale.Pixels(65), scale.Pixels(144), right: true);
                IntPtr menu = WaitForThemedMenu(desktop, owner);
                var menuClient = desktop.Client(menu);
                int columnHeight = (menuClient.Height - scale.Pixels(10)) / 5;
                int MenuRow(int index) => scale.Pixels(5) + index * columnHeight + columnHeight / 2;
                desktop.Click(menu, scale.Pixels(70), MenuRow(0)); // Name is required.
                desktop.Click(menu, scale.Pixels(70), MenuRow(1));
                WaitForState(() => desktop.FindThemedMenu(owner) == menu
                    && !SavedColumn(desktop, "modified").GetProperty("visible").GetBoolean(),
                    "Changing the modified column closed the header menu or failed to hide it.");
                desktop.Click(menu, scale.Pixels(70), MenuRow(4));
                WaitForState(() => desktop.FindThemedMenu(owner) == menu
                    && SavedColumn(desktop, "created").GetProperty("visible").GetBoolean()
                    && SavedColumn(desktop, "name").GetProperty("visible").GetBoolean(),
                    "The same menu did not show Created while keeping Name visible.");
                desktop.Key(owner, Escape);
                WaitForState(() => desktop.FindThemedMenu(owner) == IntPtr.Zero,
                    "Escape did not dismiss the header menu.");

                desktop.Drag(owner, scale.Pixels(185), scale.Pixels(144),
                    scale.Pixels(225), scale.Pixels(144));
                WaitForState(() =>
                {
                    var name = SavedColumn(desktop, "name");
                    return !name.GetProperty("automatic").GetBoolean()
                        && name.GetProperty("width").GetInt32() == 220;
                }, "Dragging the edge did not save the manual width.");
                desktop.MovePointer(owner, scale.Pixels(500), scale.Pixels(500));
                WaitForFrame(owner, artifacts, "dragged-edge", frame =>
                    Edge(scale, 228).Count(frame, DraculaBorder, 8) >= scale.Pixels(12)
                        ? null : "The name-column border did not follow the width change.");
                manual = ReadShared(desktop.PreferencesPath);
                RequireCleanExit(desktop);
            }

            string automatic;
            string reopened = Directory.CreateDirectory(Path.Combine(artifacts, "manual-restart")).FullName;
            using (var desktop = new PrivateDesktop(executable, root, reopened, manual))
            {
                IntPtr owner = desktop.WaitForWindow("details-columns");
                WaitForWatchedListing(desktop);
                var scale = new Scale(desktop.Client(owner).Dpi);
                WaitForFrame(owner, reopened, "restored-manual-edge", frame =>
                    Edge(scale, 228).Count(frame, DraculaBorder, 8) >= scale.Pixels(12)
                        ? null : "A restart did not restore the saved manual column width.");
                desktop.Click(owner, scale.Pixels(225), scale.Pixels(144));
                desktop.Click(owner, scale.Pixels(225), scale.Pixels(144));
                WaitForState(() => SavedColumn(desktop, "name").GetProperty("automatic").GetBoolean(),
                    "Double-clicking the edge did not return the column to automatic width.");
                desktop.MovePointer(owner, scale.Pixels(500), scale.Pixels(500));
                WaitForFrame(owner, reopened, "fitted-edge", frame =>
                    Edge(scale, 228).Count(frame, DraculaBorder, 8) < scale.Pixels(8)
                        ? null : "Automatic sizing did not shrink the short name column.");
                automatic = ReadShared(desktop.PreferencesPath);
                RequireCleanExit(desktop);
            }

            string autoRestart = Directory.CreateDirectory(Path.Combine(artifacts, "auto-restart")).FullName;
            using var restored = new PrivateDesktop(executable, root, autoRestart, automatic);
            IntPtr window = restored.WaitForWindow("details-columns");
            WaitForWatchedListing(restored);
            var restoredScale = new Scale(restored.Client(window).Dpi);
            var content = new Region(restoredScale.Pixels(33), restoredScale.Pixels(162),
                restoredScale.Pixels(75), restoredScale.Pixels(25));
            WaitForFrame(window, autoRestart, "restored-auto-edge", frame =>
                Edge(restoredScale, 228).Count(frame, DraculaBorder, 8) < restoredScale.Pixels(8)
                && content.Count(frame, DraculaInk, 24) >= restoredScale.Pixels(15)
                    ? null : "A restart did not restore the compact automatic width and readable label.");
            RequireCleanExit(restored);
        }

        private static void StartupSelection(string executable, string artifacts)
        {
            static string Seed(string parent, string marker)
            {
                Directory.CreateDirectory(parent);
                for (int index = 0; index < 60; index++)
                    File.WriteAllText(Path.Combine(parent, $"row-{index:00}.txt"), "Decoy");
                string item = Path.Combine(parent, "zzz 選択 対象.txt");
                File.WriteAllText(item, marker);
                return item;
            }

            string coldParent = Path.Combine(artifacts, "cold 起動先");
            string warmParent = Path.Combine(artifacts, "warm 起動先");
            string coldItem = Seed(coldParent, "Cold item");
            string warmItem = Seed(warmParent, "Warm item");
            using var desktop = new PrivateDesktop(executable, coldItem, artifacts, DraculaSettings, selectItem: true);
            IntPtr cold = desktop.WaitForWindow(Path.GetFileName(coldParent));

            void ExpectSelectedItem(IntPtr window, string item, string marker, string capture)
            {
                var client = desktop.Client(window);
                var scale = new Scale(client.Dpi);
                var rows = new Region(scale.Pixels(35), scale.Pixels(162),
                    scale.Pixels(350), client.Height - scale.Pixels(205));
                WaitForFrame(window, artifacts, capture, frame =>
                    rows.Count(frame, DraculaSelected, 8) > scale.Pixels(600)
                        ? null : "The selected row was not scrolled into view.");

                // Renaming verifies the exact selected file without using the shared clipboard.
                desktop.Key(window, 0x71); // F2
                var editor = new Region(scale.Pixels(130), scale.Pixels(132), scale.Pixels(270), scale.Pixels(24));
                WaitForFrame(window, artifacts, capture + "-rename", frame =>
                    editor.Count(frame, DraculaSelected, 5) > scale.Pixels(60)
                        ? null : "F2 did not edit the selected item.");
                const string replacement = "selected-item-renamed.txt";
                desktop.TypeText(window, replacement);
                desktop.Key(window, 0x0d); // Enter
                string renamed = Path.Combine(Path.GetDirectoryName(item)!, replacement);
                WaitForState(() => File.Exists(renamed), "The selected item was not renamed.");
                if (File.Exists(item) || File.ReadAllText(renamed) != marker)
                    throw new InvalidOperationException("A different item was selected for rename.");
            }

            ExpectSelectedItem(cold, coldItem, "Cold item", "startup-selection-cold");
            desktop.LaunchAnother(warmItem, selectItem: true);
            IntPtr warm = desktop.WaitForWindow(Path.GetFileName(warmParent));
            if (warm == cold || desktop.ExplorerWindows().Count != 2)
                throw new InvalidOperationException("The selection launch did not open a new window in the original process.");
            ExpectSelectedItem(warm, warmItem, "Warm item", "startup-selection-warm");
            desktop.CloseWindow(warm);
            WaitForState(() => desktop.ExplorerWindows().Count == 1, "The forwarded window did not close.");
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
            WaitForWatchedListing(desktop);
            desktop.Click(window, client.Width - scale.Pixels(AddressEditButtonFromRight), scale.Pixels(70));
            var editField = new Region(scale.Pixels(265), scale.Pixels(55), scale.Pixels(435), scale.Pixels(30));
            WaitForFrame(window, artifacts, "address-edit", frame =>
                editField.Count(frame, 0x44475a) >= scale.Pixels(80)
                    ? null : "The address editor did not select the current path.");
            desktop.TypeText(window, "mdp");
            var candidateBorder = new Region(scale.Pixels(410), scale.Pixels(87), scale.Pixels(270), scale.Pixels(7));
            var candidates = new Region(scale.Pixels(178), scale.Pixels(99), scale.Pixels(205), scale.Pixels(21));
            WaitForFrame(window, artifacts, "address-candidate", frame =>
                candidateBorder.Count(frame, DraculaBorder, 12) > scale.Pixels(100)
                    && candidates.Count(frame, DraculaInk, 24) >= scale.Pixels(45)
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
            WaitForWatchedListing(desktop);
            WaitForFrame(window, artifacts, "before",
                frame => popup.Count(frame, DraculaSurface) > popup.Area / 2
                    ? null : "The empty file pane did not render in Dracula.");

            desktop.Click(window, x, y, right: true);
            IntPtr menu = WaitForThemedMenu(desktop, window);
            WaitForFrame(menu, artifacts, "menu-dracula", frame =>
            {
                var area = new Region(0, 0, frame.Width, frame.Height);
                var leading = new Region(scale.Pixels(12), scale.Pixels(5), scale.Pixels(17), frame.Height - scale.Pixels(10));
                var labels = new Region(scale.Pixels(36), scale.Pixels(5), scale.Pixels(128), frame.Height - scale.Pixels(10));
                if (area.Count(frame, DraculaBorder) < 40)
                    return "The popup's Dracula border was missing.";
                if (area.Count(frame, DraculaSurface) < area.Area / 2)
                    return "The popup did not use the Dracula surface.";
                if (leading.Count(frame, DraculaInk, 24) < 20)
                    return "The left column did not render the menu icons.";
                if (labels.Count(frame, DraculaInk, 24) < 30)
                    return "The popup did not render readable Dracula-colored labels.";
                return null;
            });

            desktop.Key(window, Escape);
            WaitForState(() => desktop.FindThemedMenu(window) == IntPtr.Zero, "Escape did not close the Altove menu.");
            RequireCleanExit(desktop);
        }

        private static IntPtr WaitForThemedMenu(PrivateDesktop desktop, IntPtr owner)
        {
            IntPtr menu = IntPtr.Zero;
            WaitForState(() => (menu = desktop.FindThemedMenu(owner)) != IntPtr.Zero,
                "The themed popup did not open as an owned window.");
            return menu;
        }

        private static void ContextMenuLayout(string executable, string artifacts)
        {
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, "menu-layout-folder")).FullName;
            const string layout =
                ",\"context_layouts\":{\"altove_background\":["
                + "{\"key\":{\"altove\":\"menu:new-folder\"},\"visible\":true},"
                + "{\"key\":{\"altove\":\"menu:settings\"},\"visible\":false},"
                + "{\"key\":{\"separator\":1},\"visible\":false},"
                + "{\"key\":{\"altove\":\"menu:refresh\"},\"visible\":true}]}";
            string settings = DraculaSettings.Insert(DraculaSettings.Length - 1, layout);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("menu-layout-folder");
            var client = desktop.Client(window);
            var scale = new Scale(client.Dpi);
            int menuX = client.Width - scale.Pixels(30);
            int menuY = scale.Pixels(230);
            const string Listing = "altove_perf browse_sorted ";
            WaitForState(() => Regex.Matches(desktop.ReadStandardError(), Listing).Count >= 2,
                "Fixture folder initial and watched listings were not ready.");
            int listings = Regex.Matches(desktop.ReadStandardError(), Listing).Count;
            desktop.Click(window, menuX, menuY, right: true);
            IntPtr menu = WaitForThemedMenu(desktop, window);
            WaitForFrame(menu, artifacts, "hidden-rows", frame =>
                new Region(0, 0, frame.Width, frame.Height).Count(frame, DraculaBorder) > 40
                    ? null : "The custom menu did not open.");
            // Hidden Settings and the hidden separator do not consume space before Refresh.
            desktop.Click(menu, scale.Pixels(90), scale.Pixels(44));
            WaitForState(() => Regex.Matches(desktop.ReadStandardError(), Listing).Count > listings,
                "The hidden menu entries displaced Refresh from the second row.");

            desktop.Click(window, menuX, menuY, right: true);
            menu = WaitForThemedMenu(desktop, window);
            WaitForFrame(menu, artifacts, "custom-order", frame =>
                new Region(0, 0, frame.Width, frame.Height).Count(frame, DraculaBorder) > 40
                    ? null : "The custom menu did not reopen.");

            // The first configured row is New Folder and is clickable outside the Explorer window.
            WindowBounds ownerBounds = desktop.Bounds(window);
            WindowBounds menuBounds = desktop.Bounds(menu);
            int firstActionX = desktop.Client(menu).Width - scale.Pixels(15);
            int firstActionY = scale.Pixels(18);
            if (menuBounds.X + firstActionX < ownerBounds.X + ownerBounds.Width)
                throw new InvalidOperationException("The menu action did not extend beyond the Explorer client.");
            desktop.Click(menu, firstActionX, firstActionY);
            WaitForState(() => desktop.FindThemedMenu(window) == IntPtr.Zero,
                "Clicking the first configured row did not close the menu.");
            desktop.TypeText(window, "from-context-menu");
            desktop.Key(window, 0x0d);
            WaitForState(() => Directory.Exists(Path.Combine(folder, "from-context-menu")),
                "The reordered first menu item did not create the folder.");
            int exit = -1;
            WaitForState(() =>
            {
                try
                {
                    exit = desktop.Close(timeoutMs: 200);
                    return true;
                }
                catch (TimeoutException)
                {
                    return false; // The owner rejects closing while the Shell still reports a busy operation.
                }
            }, "Altove did not exit after the new-folder operation.");
            if (exit != 0)
                throw new InvalidOperationException($"Altove exited with code {exit}. See {desktop.StandardErrorPath}");
        }

        private static void FolderSizes(string executable, string artifacts)
        {
            const string folderName = "folder-sizes";
            string folder = Directory.CreateDirectory(Path.Combine(artifacts, folderName)).FullName;
            string empty = Directory.CreateDirectory(Path.Combine(folder, "empty", "child")).FullName;
            string nested = Directory.CreateDirectory(Path.Combine(folder, "nested", "child")).FullName;
            File.WriteAllBytes(Path.Combine(nested, "fixture.bin"), new byte[1536]);

            const string fixedColumns = ",\"default_view\":{\"columns\":["
                + "{\"column\":\"name\",\"width\":380,\"visible\":true,\"automatic\":false},"
                + "{\"column\":\"modified\",\"width\":166,\"visible\":true,\"automatic\":false},"
                + "{\"column\":\"kind\",\"width\":125,\"visible\":true,\"automatic\":false},"
                + "{\"column\":\"size\",\"width\":102,\"visible\":true,\"automatic\":false}]}";
            string settings = DraculaSettings.Insert(DraculaSettings.Length - 1, fixedColumns);
            using var desktop = new PrivateDesktop(executable, folder, artifacts, settings);
            IntPtr window = desktop.WaitForWindow(folderName);
            var scale = new Scale(desktop.Client(window).Dpi);
            // Fixed detail columns keep the size probe stable while sizes are being updated.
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
                + ",\"context_menu\":\"altove\",\"explorer_navigation\":true"
                + ",\"quick_access\":{\"entries\":[{\"id\":8,\"kind\":\"folder\",\"path\":[" + pin
                + "]}],\"next_id\":9}}";
            using var desktop = new PrivateDesktop(executable, null, artifacts, settings);
            IntPtr window = desktop.WaitForWindow("ホーム");
            var scale = new Scale(desktop.Client(window).Dpi);
            int sidebarX = scale.Pixels(54);
            int pcY = scale.Pixels(182);
            int shortcutY = scale.Pixels(311);
            var pcRow = new Region(scale.Pixels(20), pcY - scale.Pixels(12), scale.Pixels(96), scale.Pixels(24));
            var shortcutRow = new Region(scale.Pixels(30), shortcutY - scale.Pixels(12), scale.Pixels(125), scale.Pixels(24));
            WaitForFrame(window, artifacts, "quick-access-before", frame =>
                pcRow.Count(frame, DraculaInk, 24) > 6 && shortcutRow.Count(frame, DraculaInk, 24) > 16
                    ? null : "The PC navigation row and the pinned sidebar folder were not ready.");

            void ExpectNativeSidebarMenu(int y, string captureName)
            {
                desktop.Click(window, sidebarX, y, right: true);
                IntPtr menu = IntPtr.Zero;
                WaitForState(() => (menu = desktop.FindNativeMenu()) != IntPtr.Zero,
                    "The sidebar row did not display a native Windows menu with the Altove menu selected in settings.");
                WaitForFrame(menu, artifacts, captureName, frame =>
                    frame.Width > scale.Pixels(48) && frame.Height > scale.Pixels(18)
                        ? null : "The native sidebar menu did not draw.");
                desktop.DismissNativeMenu(menu);
                WaitForState(() => desktop.FindNativeMenu() == IntPtr.Zero,
                    "The native sidebar menu did not close.");
            }

            ExpectNativeSidebarMenu(pcY, "sidebar-pc-menu");
            ExpectNativeSidebarMenu(shortcutY, "sidebar-pinned-menu");

            int pinnedX = scale.Pixels(262);
            int pinnedY = scale.Pixels(181);
            var pinnedRow = new Region(scale.Pixels(232), pinnedY - scale.Pixels(9), scale.Pixels(125), scale.Pixels(18));
            WaitForFrame(window, artifacts, "home-pin", frame =>
                pinnedRow.Count(frame, DraculaInk, 24) > 16 ? null : "The pinned folder was not displayed in Home.");
            desktop.Click(window, pinnedX, pinnedY, right: true);
            IntPtr pinMenu = WaitForThemedMenu(desktop, window);
            WaitForFrame(pinMenu, artifacts, "home-pin-menu", frame =>
                new Region(0, 0, frame.Width, frame.Height).Count(frame, DraculaBorder) > 80
                    ? null : "Right-click did not open the pinned folder menu.");
            // Four navigation rows, four transfer rows, and rename precede Unpin.
            desktop.Click(pinMenu, scale.Pixels(48), scale.Pixels(5 + 9 * 26 + 2 * 9 + 13));
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"quick_access\"\\s*:\\s*\\{\\s*\"entries\"\\s*:\\s*\\[\\s*\\]"),
                "The saved quick access still contained the removed folder.");
            if (!Directory.Exists(pinned))
                throw new InvalidOperationException("Unpinning removed the folder from disk.");
            RequireCleanExit(desktop);
        }

        private static void QuickAccessPins(string executable, string artifacts)
        {
            string root = Directory.CreateDirectory(Path.Combine(artifacts, "qa-pins")).FullName;
            string menuFolder = Directory.CreateDirectory(Path.Combine(root, "01-menu-folder")).FullName;
            string dragFolder = Directory.CreateDirectory(Path.Combine(root, "02-drag-folder")).FullName;
            string menuTab = Directory.CreateDirectory(Path.Combine(root, "03-menu-tab")).FullName;
            string dragTab = Directory.CreateDirectory(Path.Combine(root, "04-drag-tab")).FullName;
            string file = Path.Combine(root, "05-file.txt");
            File.WriteAllText(file, "Folders only");
            string settings = WorkspaceSettings[..^1] + ",\"quick_access\":{\"entries\":["
                + "{\"id\":8,\"kind\":\"group\",\"name\":\"Pin target\",\"children\":[]}],\"next_id\":9}}";
            string persisted;
            using (var desktop = new PrivateDesktop(executable, root, artifacts, settings))
            {
                IntPtr owner = desktop.WaitForWindow("qa-pins");
                var scale = new Scale(desktop.Client(owner).Dpi);
                int listX = scale.Pixels(290);
                int Row(int index) => scale.Pixels(175 + index * 31);
                int tabX = scale.Pixels(206);
                int tabY = scale.Pixels(TabCenterY);
                int quickX = scale.Pixels(82);
                int headerY = scale.Pixels(281);
                int groupY = scale.Pixels(305);
                var view = new Region(listX - scale.Pixels(42), Row(0) - scale.Pixels(11), scale.Pixels(145), scale.Pixels(140));
                WaitForFrame(owner, artifacts, "pin-source-rows", frame =>
                    view.Count(frame, DraculaInk, 24) > 90 ? null : "The four folders and the file were not drawn.");

                desktop.Click(owner, listX, Row(0), right: true);
                IntPtr menu = WaitForThemedMenu(desktop, owner);
                WaitForFrame(menu, artifacts, "pin-folder-menu", frame =>
                    frame.Height > scale.Pixels(289) ? null : "The folder did not open its complete context menu.");
                desktop.Click(menu, scale.Pixels(67), scale.Pixels(5 + 9 * 26 + 2 * 9 + 13));
                WaitForState(() => ReadPinned(desktop.PreferencesPath, menuFolder, null) == 1,
                    "The folder context menu did not add the folder at the root.");

                desktop.Drag(owner, listX, Row(1), quickX, groupY);
                WaitForState(() => ReadPinned(desktop.PreferencesPath, dragFolder, 8) == 1,
                    "Dragging a folder over the group did not add it inside that group.");
                desktop.Drag(owner, listX, Row(4), quickX, groupY);
                Thread.Sleep(150);
                if (!File.Exists(file) || ReadPinned(desktop.PreferencesPath, file, 8) != 0
                    || ReadPinned(desktop.PreferencesPath, file, null) != 0)
                    throw new InvalidOperationException("Dropping a file in Quick Access registered or moved the file.");

                var secondTab = new Region(scale.Pixels(160), scale.Pixels(7), scale.Pixels(85), scale.Pixels(5));
                void OpenBackgroundTab(int index)
                {
                    int listed = Regex.Matches(desktop.ReadStandardError(), "altove_perf browse_sorted ").Count;
                    desktop.MiddleClick(owner, listX, Row(index));
                    WaitForState(() => Regex.Matches(desktop.ReadStandardError(), "altove_perf browse_sorted ").Count > listed,
                        "The background folder tab did not finish loading.");
                    WaitForFrame(owner, artifacts, $"pin-open-tab-{index}", frame =>
                        secondTab.Count(frame, DraculaBorder, 12) >= scale.Pixels(45)
                            ? null : "The target did not open in a background tab.");
                }
                void CloseBackgroundTab(int index)
                {
                    desktop.MiddleClick(owner, tabX, tabY);
                    WaitForFrame(owner, artifacts, $"pin-close-tab-{index}", frame =>
                        secondTab.Count(frame, DraculaBorder, 12) < scale.Pixels(25)
                            ? null : "The background tab did not close.");
                }

                OpenBackgroundTab(2);
                desktop.Click(owner, tabX, tabY, right: true);
                IntPtr tabMenu = WaitForThemedMenu(desktop, owner);
                VisualFrame tabFrame = WaitForFrame(tabMenu, artifacts, "pin-inactive-tab-menu", frame =>
                    frame.Height > scale.Pixels(130) ? null : "The inactive tab menu was incomplete.");
                desktop.Click(tabMenu, scale.Pixels(70), tabFrame.Height - scale.Pixels(18));
                WaitForState(() => ReadPinned(desktop.PreferencesPath, menuTab, null) == 1,
                    "The tab menu did not register the clicked inactive tab.");
                if (desktop.Title(owner) != "qa-pins")
                    throw new InvalidOperationException("Pinning an inactive tab changed the active folder.");
                CloseBackgroundTab(2);

                OpenBackgroundTab(3);
                desktop.Drag(owner, tabX, tabY, quickX, headerY);
                WaitForState(() => ReadPinned(desktop.PreferencesPath, dragTab, null) == 1,
                    "Dropping a tab on the Quick Access header did not register it.");
                if (desktop.ExplorerWindows().Count != 1)
                    throw new InvalidOperationException("Registering a tab also detached it.");
                CloseBackgroundTab(3);

                WindowBounds original = desktop.Bounds(owner);
                var originalTarget = desktop.ScreenCoordinates(owner, quickX, headerY);
                const string guideTitle = "クイックアクセスに追加";
                desktop.Drag(owner, scale.Pixels(55), tabY, quickX, headerY, () =>
                {
                    IntPtr guide = desktop.WaitForWindow(guideTitle, timeoutMs: 2000);
                    WindowBounds bounds = desktop.Bounds(guide);
                    if (originalTarget.X < bounds.X || originalTarget.X >= bounds.X + bounds.Width
                        || originalTarget.Y < bounds.Y || originalTarget.Y >= bounds.Y + bounds.Height)
                        throw new InvalidOperationException("The sole-tab guide did not cover the original Quick Access target.");
                });
                WaitForState(() => desktop.Bounds(owner) == original
                    && desktop.FindWindow(guideTitle) == IntPtr.Zero
                    && ReadPinned(desktop.PreferencesPath, root, null) == 1,
                    "The sole tab was not registered without moving the source window.");
                persisted = ReadShared(desktop.PreferencesPath);
                RequireCleanExit(desktop);
            }

            string reopened = Directory.CreateDirectory(Path.Combine(artifacts, "reopened")).FullName;
            using var restarted = new PrivateDesktop(executable, root, reopened, persisted);
            IntPtr window = restarted.WaitForWindow("qa-pins");
            var restartedScale = new Scale(restarted.Client(window).Dpi);
            var nested = new Region(restartedScale.Pixels(42), restartedScale.Pixels(331),
                restartedScale.Pixels(135), restartedScale.Pixels(33));
            VisualFrame after = WaitForFrame(window, reopened, "pin-restored-after-restart", frame =>
                nested.FindFirstRow(frame, DraculaInk) >= 0 ? null : "The grouped shortcut was not restored.");
            restarted.Click(window, restartedScale.Pixels(75), nested.FindFirstRow(after, DraculaInk) + restartedScale.Pixels(3));
            restarted.WaitForWindow("02-drag-folder");
            RequireCleanExit(restarted);
        }

        private static int ReadPinned(string settings, string path, long? parent)
        {
            using var data = JsonDocument.Parse(ReadShared(settings));
            var entries = data.RootElement.GetProperty("quick_access").GetProperty("entries");
            if (parent.HasValue)
                entries = entries.EnumerateArray().Single(item => item.GetProperty("id").GetInt64() == parent.Value)
                    .GetProperty("children");
            return entries.EnumerateArray().Count(item => item.TryGetProperty("path", out var units)
                && new string(units.EnumerateArray().Select(unit => (char)unit.GetInt32()).ToArray()) == path);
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
            WaitForFrame(window, artifacts, "interaction-settings", frame =>
                header.Count(frame, DraculaPanel) >= header.Area / 5 ? null : "Settings did not open.");
            desktop.Click(window, dialogLeft + scale.Pixels(55), dialogTop + scale.Pixels(151));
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

            desktop.Click(window, dialogLeft + scale.Pixels(210), dialogTop + scale.Pixels(27));
            var searchField = new Region(dialogLeft + scale.Pixels(98), dialogTop + scale.Pixels(18),
                scale.Pixels(38), scale.Pixels(22));
            WaitForFrame(window, artifacts, "theme-search-focused", frame =>
                searchField.Count(frame, DraculaAccent, 12) >= scale.Pixels(6)
                    ? null : "The settings search did not receive focus.");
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

            // Reopen the category to clear the filtered view, then draft from the active preset.
            desktop.Click(window, dialogLeft + scale.Pixels(55), dialogTop + scale.Pixels(151));
            WaitForFrame(window, artifacts, "theme-category-after-filter", frame =>
                body.FindFirstRow(frame, DarkAccent) >= 0 ? null : "The theme category did not reopen.");
            desktop.Click(window, dialogLeft + scale.Pixels(220), dialogTop + scale.Pixels(165));
            var preview = new Region(dialogLeft + scale.Pixels(434), dialogTop + scale.Pixels(170),
                dialogWidth - scale.Pixels(464), scale.Pixels(191));
            WaitForFrame(window, artifacts, "theme-editor-open", frame =>
                preview.Count(frame, 0xeef1f4) >= scale.Pixels(500)
                    ? null : "The custom theme editor did not show the active preset preview.");
            desktop.TypeText(window, "検証テーマ");
            void ReplaceSurface(string value)
            {
                desktop.Click(window, dialogLeft + scale.Pixels(325), dialogTop + scale.Pixels(218));
                desktop.Key(window, 0x24); // Home
                for (int i = 0; i < 7; i++)
                    desktop.Key(window, 0x2e); // Delete
                desktop.TypeText(window, value);
            }
            void SaveCustomTheme() =>
                desktop.Click(window, dialogLeft + scale.Pixels(212), dialogTop + scale.Pixels(571));

            const int customSurface = 0xfbeae1;
            ReplaceSurface("#FBEAE1");
            WaitForFrame(window, artifacts, "theme-custom-preview", frame =>
                preview.Count(frame, customSurface) >= scale.Pixels(100)
                    && body.Count(frame, GitHubLightSurface) > body.Area / 2
                    ? null : "The custom surface did not repaint the draft preview only.");
            if (ReadShared(desktop.PreferencesPath).Contains("検証テーマ"))
                throw new InvalidOperationException("The unsaved theme was persisted.");

            SaveCustomTheme();
            WaitForFrame(window, artifacts, "theme-custom-applied", frame =>
                body.Count(frame, customSurface) > body.Area / 2
                    ? null : "Saving the custom theme did not repaint settings.");
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"theme\"\\s*:\\s*\\{\\s*\"custom\"\\s*:\\s*1\\s*\\}"),
                "Saving did not persist the custom theme selection.");

            desktop.Click(window, dialogLeft + dialogWidth - scale.Pixels(126), dialogTop + scale.Pixels(201));
            WaitForFrame(window, artifacts, "theme-edit-open", frame =>
                preview.Count(frame, 0xeef1f4) >= scale.Pixels(500)
                    ? null : "The saved custom theme did not reopen for editing.");
            const int editedSurface = 0xf1ebfa;
            ReplaceSurface("#F1EBFA");
            WaitForFrame(window, artifacts, "theme-edit-preview", frame =>
                preview.Count(frame, editedSurface) >= scale.Pixels(100)
                    && body.Count(frame, customSurface) > body.Area / 2
                    ? null : "The edited draft did not leave the active custom theme in use.");
            SaveCustomTheme();
            VisualFrame edited = WaitForFrame(window, artifacts, "theme-custom-edited", frame =>
                body.Count(frame, editedSurface) > body.Area / 2
                    ? null : "Saving the edited theme did not repaint settings.");
            WaitForState(() => Regex.IsMatch(ReadShared(desktop.PreferencesPath),
                "\"surface\"\\s*:\\s*" + editedSurface),
                "Saving did not persist the edited color.");

            desktop.Click(window, dialogLeft + dialogWidth - scale.Pixels(57), dialogTop + scale.Pixels(207));
            var confirmation = new Region(dialogLeft + scale.Pixels(160), dialogTop + scale.Pixels(218),
                dialogWidth - scale.Pixels(184), scale.Pixels(37));
            WaitForFrame(window, artifacts, "theme-confirm-delete", frame =>
                confirmation.CountDifferent(frame, edited, 12) >= scale.Pixels(200)
                    ? null : "The custom theme removal confirmation did not render.");
            desktop.Click(window, dialogLeft + scale.Pixels(363), dialogTop + scale.Pixels(230));
            WaitForState(() =>
            {
                string saved = ReadShared(desktop.PreferencesPath);
                return Regex.IsMatch(saved, "\"theme\"\\s*:\\s*\"system\"") && !saved.Contains("検証テーマ");
            },
                "Deleting the active custom theme did not restore the system theme.");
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
                WaitForFrame(window, caseDirectory, "before",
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
                    if (desktop.FindThemedMenu(window) != IntPtr.Zero)
                        throw new InvalidOperationException("The right-drag also opened a context menu.");

                    desktop.Click(window, x, y, right: true);
                    IntPtr menu = WaitForThemedMenu(desktop, window);
                    WaitForFrame(menu, caseDirectory, "short-right-click", frame =>
                        new Region(0, 0, frame.Width, frame.Height).Count(frame, DraculaBorder) > 40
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
            WaitForWatchedListing(desktop);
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

        private static void RequireCleanExit(PrivateDesktop desktop, int timeoutMs = 5000)
        {
            int code = desktop.Close(timeoutMs);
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
