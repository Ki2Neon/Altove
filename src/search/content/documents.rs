use std::{
    collections::HashMap,
    ffi::OsString,
    io::{Cursor, Read, Write},
    process::{Command, Stdio},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use calamine::{Reader as _, Xlsx, open_workbook_from_rs};
use quick_xml::{
    Reader,
    events::{BytesRef, BytesStart, Event},
};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use super::{ContentError, Format, TEXT_LIMIT, decode_text};

const WORKER: &str = "--altove-search-extract-v1";
const EXTRACT_LIMIT: usize = 16 * 1024 * 1024;
const ARCHIVE_LIMIT: u64 = 64 * 1024 * 1024;
const MEMBERS_LIMIT: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(8);
const POLL_INTERVAL: Duration = Duration::from_millis(15);

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Segment {
    pub(super) location: String,
    pub(super) text: String,
}

pub(crate) fn run_extract_worker(
    args: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
) -> bool {
    if args.peek().is_none_or(|arg| arg != WORKER) {
        return false;
    }
    args.next();
    let result = args
        .next()
        .filter(|_| args.next().is_none())
        .as_ref()
        .and_then(Format::from_token)
        .ok_or(ContentError)
        .and_then(run_worker);
    if result.is_err() {
        std::process::exit(1);
    }
    true
}

fn run_worker(format: Format) -> Result<(), ContentError> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(TEXT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ContentError)?;
    if bytes.len() > TEXT_LIMIT {
        return Err(ContentError);
    }
    let segments = parse(format, &bytes)?;
    let output = serde_json::to_vec(&segments).map_err(|_| ContentError)?;
    if output.len() > EXTRACT_LIMIT {
        return Err(ContentError);
    }
    std::io::stdout()
        .lock()
        .write_all(&output)
        .map_err(|_| ContentError)
}

static SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Slot;

impl Slot {
    fn acquire(cancelled: &AtomicBool) -> Result<Self, ContentError> {
        let (count, ready) = &SLOTS;
        let mut used = count.lock().map_err(|_| ContentError)?;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(ContentError);
            }
            if *used < 2 {
                *used += 1;
                return Ok(Self);
            }
            (used, _) = ready
                .wait_timeout(used, POLL_INTERVAL)
                .map_err(|_| ContentError)?;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, ready) = &SLOTS;
        if let Ok(mut used) = count.lock() {
            *used -= 1;
            ready.notify_one();
        }
    }
}

pub(super) fn extract(
    format: Format,
    bytes: Vec<u8>,
    cancelled: &AtomicBool,
) -> Result<Vec<Segment>, ContentError> {
    let _slot = Slot::acquire(cancelled)?;
    let binary = std::env::current_exe().map_err(|_| ContentError)?;
    let mut command = Command::new(binary);
    command
        .arg(WORKER)
        .arg(format.token())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    let mut child = command.spawn().map_err(|_| ContentError)?;
    #[cfg(windows)]
    let _job = match worker_job(&child) {
        Ok(job) => job,
        Err(error) => {
            // A child without a job must never receive document bytes.
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let mut input = child.stdin.take().expect("piped child stdin");
    let output = child.stdout.take().expect("piped child stdout");
    thread::scope(|scope| {
        let write = scope.spawn(move || input.write_all(&bytes));
        let read = scope.spawn(move || {
            let mut response = Vec::new();
            output
                .take(EXTRACT_LIMIT as u64 + 1)
                .read_to_end(&mut response)?;
            Ok::<_, std::io::Error>(response)
        });
        let started = Instant::now();
        let finished = loop {
            if cancelled.load(Ordering::Relaxed) || started.elapsed() >= TIMEOUT {
                break false;
            }
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Err(_) => break false,
            }
        };
        if !finished {
            let _ = child.kill();
        }
        let _ = child.wait();
        let written = write.join().map_err(|_| ContentError)?.is_ok();
        let response = read
            .join()
            .map_err(|_| ContentError)?
            .map_err(|_| ContentError)?;
        if !finished || !written || response.len() > EXTRACT_LIMIT {
            return Err(ContentError);
        }
        serde_json::from_slice(&response).map_err(|_| ContentError)
    })
}

#[cfg(windows)]
fn worker_job(child: &std::process::Child) -> Result<WorkerJob, ContentError> {
    use std::os::windows::io::AsRawHandle;
    use windows::{
        Win32::{
            Foundation::HANDLE,
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        },
        core::PCWSTR,
    };

    // SAFETY: a private unnamed job is configured before the child's input pipe is used.
    let handle = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|_| ContentError)?;
    let job = WorkerJob(handle);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = 192 * 1024 * 1024;
    // SAFETY: limits is initialized and the process handle remains owned by Child.
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .and_then(|()| AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())))
    }
    .map_err(|_| ContentError)?;
    Ok(job)
}

#[cfg(windows)]
struct WorkerJob(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for WorkerJob {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the job handle.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

fn parse(format: Format, bytes: &[u8]) -> Result<Vec<Segment>, ContentError> {
    let mut result = Segments::default();
    match format {
        Format::Pdf => {
            let document = pdf_extract::Document::load_mem(bytes).map_err(|_| ContentError)?;
            if document.is_encrypted() {
                return Err(ContentError);
            }
            for page in document.get_pages().keys() {
                let mut text = String::new();
                let mut output = pdf_extract::PlainTextOutput::new(&mut text);
                pdf_extract::output_doc_page(&document, &mut output, *page)
                    .map_err(|_| ContentError)?;
                result.push(format!("ページ {page}"), text)?;
            }
        }
        Format::Docx | Format::Xlsx | Format::Pptx => {
            let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| ContentError)?;
            validate_archive(&mut archive)?;
            match format {
                Format::Docx => {
                    let xml = member(&mut archive, "word/document.xml")?;
                    for (index, text) in paragraphs(&xml)?.into_iter().enumerate() {
                        result.push(format!("段落 {}", index + 1), text)?;
                    }
                }
                Format::Xlsx => {
                    let mut workbook: Xlsx<_> =
                        open_workbook_from_rs(Cursor::new(bytes)).map_err(|_| ContentError)?;
                    for sheet in workbook.sheet_names() {
                        let cells = workbook.worksheet_range(&sheet).map_err(|_| ContentError)?;
                        let (start_row, start_column) = cells.start().unwrap_or_default();
                        for (row, column, cell) in cells.used_cells() {
                            let row = start_row
                                .checked_add(row as u32)
                                .and_then(|row| row.checked_add(1))
                                .ok_or(ContentError)?;
                            let column = start_column
                                .checked_add(column as u32)
                                .ok_or(ContentError)?;
                            result.push(
                                format!("{sheet}!{}{row}", column_label(column)),
                                cell.to_string(),
                            )?;
                        }
                    }
                }
                Format::Pptx => {
                    let presentation = member(&mut archive, "ppt/presentation.xml")?;
                    let relationships = member(&mut archive, "ppt/_rels/presentation.xml.rels")?;
                    let ordered = slide_parts(&presentation, &relationships)?;
                    for (index, path) in ordered.into_iter().enumerate() {
                        let xml = member(&mut archive, &path)?;
                        result.push(
                            format!("スライド {}", index + 1),
                            paragraphs(&xml)?.join("\n"),
                        )?;
                    }
                }
                _ => unreachable!(),
            }
        }
        Format::Text => return Err(ContentError),
    }
    if result.segments.is_empty() {
        return Err(ContentError);
    }
    Ok(result.segments)
}

#[derive(Default)]
struct Segments {
    segments: Vec<Segment>,
    bytes: usize,
}

impl Segments {
    fn push(&mut self, location: String, text: String) -> Result<(), ContentError> {
        if !text.trim().is_empty() {
            self.bytes = self
                .bytes
                .saturating_add(location.len())
                .saturating_add(text.len())
                .saturating_add(size_of::<Segment>());
            if self.bytes > EXTRACT_LIMIT {
                return Err(ContentError);
            }
            self.segments.push(Segment { location, text });
        }
        Ok(())
    }
}

type OfficeArchive<'a> = ZipArchive<Cursor<&'a [u8]>>;

fn validate_archive(archive: &mut OfficeArchive<'_>) -> Result<(), ContentError> {
    if archive.len() > MEMBERS_LIMIT {
        return Err(ContentError);
    }
    let mut total = 0;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|_| ContentError)?;
        let size = entry.size();
        total = u64::saturating_add(total, size);
        if size > EXTRACT_LIMIT as u64 || total > ARCHIVE_LIMIT {
            return Err(ContentError);
        }
    }
    Ok(())
}

fn member(archive: &mut OfficeArchive<'_>, name: &str) -> Result<Vec<u8>, ContentError> {
    let mut data = Vec::new();
    archive
        .by_name(name)
        .map_err(|_| ContentError)?
        .take(EXTRACT_LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| ContentError)?;
    if data.len() > EXTRACT_LIMIT {
        return Err(ContentError);
    }
    Ok(data)
}

fn paragraphs(xml: &[u8]) -> Result<Vec<String>, ContentError> {
    let text = decode_text(xml, false)?;
    let mut reader = Reader::from_str(&text);
    let mut paragraphs: Vec<String> = Vec::new();
    let mut active = Vec::new();
    let mut inside_text = false;
    loop {
        match reader.read_event().map_err(|_| ContentError)? {
            Event::Start(tag) if tag.local_name().as_ref() == "p" => {
                active.push(paragraphs.len());
                paragraphs.push(String::new());
            }
            Event::End(tag) if tag.local_name().as_ref() == "p" => {
                active.pop();
                inside_text = false;
            }
            Event::Start(tag) if tag.local_name().as_ref() == "t" => inside_text = true,
            Event::End(tag) if tag.local_name().as_ref() == "t" => inside_text = false,
            Event::Empty(tag) if matches!(tag.local_name().as_ref(), "tab" | "br") => {
                if let Some(&index) = active.last() {
                    paragraphs[index].push(if tag.local_name().as_ref() == "tab" {
                        '\t'
                    } else {
                        '\n'
                    });
                }
            }
            Event::Text(text) if inside_text => {
                if let Some(&index) = active.last() {
                    paragraphs[index].push_str(&text);
                }
            }
            Event::GeneralRef(reference) if inside_text => {
                if let Some(&index) = active.last() {
                    paragraphs[index].push(character_reference(&reference)?);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(paragraphs)
}

fn character_reference(reference: &BytesRef<'_>) -> Result<char, ContentError> {
    if let Some(ch) = reference.resolve_char_ref().map_err(|_| ContentError)? {
        return Ok(ch);
    }
    Ok(match reference.as_ref() {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "apos" => '\'',
        "quot" => '"',
        _ => return Err(ContentError),
    })
}

fn attribute(tag: &BytesStart<'_>, key: &str) -> Result<Option<String>, ContentError> {
    let attribute = tag.try_get_attribute(key).map_err(|_| ContentError)?;
    attribute
        .map(|attribute| {
            Ok(quick_xml::escape::unescape(&attribute.value)
                .map_err(|_| ContentError)?
                .into_owned())
        })
        .transpose()
}

fn slide_parts(presentation: &[u8], relationships: &[u8]) -> Result<Vec<String>, ContentError> {
    let text = decode_text(relationships, false)?;
    let mut reader = Reader::from_str(&text);
    let mut paths = HashMap::new();
    loop {
        match reader.read_event().map_err(|_| ContentError)? {
            Event::Start(tag) | Event::Empty(tag)
                if tag.local_name().as_ref() == "Relationship" =>
            {
                if let Some(id) = attribute(&tag, "Id")?
                    && let Some(target) = attribute(&tag, "Target")?
                    && attribute(&tag, "TargetMode")?.as_deref() != Some("External")
                {
                    let full = target
                        .strip_prefix('/')
                        .map_or_else(|| format!("ppt/{target}"), str::to_owned);
                    if full
                        .strip_prefix("ppt/slides/")
                        .and_then(|name| name.strip_suffix(".xml"))
                        .is_some_and(|name| !name.contains(['/', '\\']) && !name.is_empty())
                    {
                        paths.insert(id, full);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let text = decode_text(presentation, false)?;
    let mut reader = Reader::from_str(&text);
    let mut order = Vec::new();
    loop {
        match reader.read_event().map_err(|_| ContentError)? {
            Event::Start(tag) | Event::Empty(tag) if tag.local_name().as_ref() == "sldId" => {
                let id = attribute(&tag, "r:id")?.ok_or(ContentError)?;
                let path = paths.get(&id).ok_or(ContentError)?;
                order.push(path.clone());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(order)
}

fn column_label(mut index: u32) -> String {
    let mut reverse = Vec::new();
    loop {
        reverse.push((b'A' + (index % 26) as u8) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    reverse.into_iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_documents_join_word_runs_and_follow_presentation_order() {
        let xml = br#"<w:document xmlns:w="x"><w:p><w:r><w:t>A&amp;</w:t></w:r><w:r><w:t>B&#32;C</w:t></w:r></w:p><w:p><w:t>next</w:t></w:p></w:document>"#;
        assert_eq!(paragraphs(xml).unwrap(), ["A&B C", "next"]);
        let main = br#"<p:presentation xmlns:p="x" xmlns:r="y"><p:sldIdLst><p:sldId r:id="r2"/><p:sldId r:id="r1"/></p:sldIdLst></p:presentation>"#;
        let links = br#"<Relationships><Relationship Id="r1" Target="slides/slide1.xml"/><Relationship Id="r2" Target="slides/slide2.xml"/></Relationships>"#;
        assert_eq!(
            slide_parts(main, links).unwrap(),
            ["ppt/slides/slide2.xml", "ppt/slides/slide1.xml"]
        );
        assert!(slide_parts(main, br#"<Relationships><Relationship Id="r1" Target="slides/../../secret.xml"/></Relationships>"#).is_err());
        assert_eq!(
            [0, 25, 26, 701, 702].map(column_label),
            ["A", "Z", "AA", "ZZ", "AAA"]
        );
    }

    #[test]
    fn content_documents_extract_packaged_word_and_pdf_text() {
        use pdf_extract::{
            Document, Object, Stream,
            content::{Content, Operation},
            dictionary,
        };

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer
            .write_all(
                "<w:document xmlns:w=\"x\"><w:p><w:t>配布 Word</w:t></w:p></w:document>".as_bytes(),
            )
            .unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let words = parse(Format::Docx, &bytes).unwrap();
        assert_eq!(words[0].location, "段落 1");
        assert_eq!(words[0].text, "配布 Word");
        assert!(parse(Format::Docx, b"not a zip container").is_err());

        let mut pdf = Document::with_version("1.5");
        let pages = pdf.new_object_id();
        let font = pdf.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
        });
        let operators = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 16.into()]),
                Operation::new("Td", vec![72.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Indexed document")]),
                Operation::new("ET", vec![]),
            ],
        };
        let stream = pdf.add_object(Stream::new(dictionary! {}, operators.encode().unwrap()));
        let page = pdf.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => stream,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } }
        });
        pdf.objects.insert(
            pages,
            dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }.into(),
        );
        let root = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        pdf.trailer.set("Root", root);
        let mut bytes = Vec::new();
        pdf.save_to(&mut bytes).unwrap();
        let extracted = parse(Format::Pdf, &bytes).unwrap();
        assert_eq!(extracted[0].location, "ページ 1");
        assert!(extracted[0].text.contains("Indexed document"));
    }

    #[test]
    fn content_documents_extract_spreadsheet_coordinates_and_slide_order() {
        fn package(parts: &[(&str, &str)]) -> Vec<u8> {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (path, payload) in parts {
                writer
                    .start_file(*path, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(payload.as_bytes()).unwrap();
            }
            writer.finish().unwrap().into_inner()
        }

        let spreadsheet = package(&[
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="台帳" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="7"><c r="C7" t="inlineStr"><is><t>日本語の値</t></is></c></row></sheetData></worksheet>"#,
            ),
        ]);
        let cells = parse(Format::Xlsx, &spreadsheet).unwrap();
        assert_eq!(cells[0].location, "台帳!C7");
        assert_eq!(cells[0].text, "日本語の値");

        let slides = package(&[
            (
                "ppt/presentation.xml",
                r#"<p:presentation xmlns:p="x" xmlns:r="y"><p:sldIdLst><p:sldId r:id="later"/><p:sldId r:id="earlier"/></p:sldIdLst></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<Relationships><Relationship Id="later" Target="slides/slide2.xml"/><Relationship Id="earlier" Target="slides/slide1.xml"/></Relationships>"#,
            ),
            (
                "ppt/slides/slide1.xml",
                r#"<p:sld xmlns:p="x" xmlns:a="y"><a:p><a:t>Last item</a:t></a:p></p:sld>"#,
            ),
            (
                "ppt/slides/slide2.xml",
                r#"<p:sld xmlns:p="x" xmlns:a="y"><a:p><a:t>First item</a:t></a:p></p:sld>"#,
            ),
        ]);
        let slides = parse(Format::Pptx, &slides).unwrap();
        assert_eq!(slides[0].location, "スライド 1");
        assert_eq!(slides[0].text, "First item");
        assert_eq!(slides[1].location, "スライド 2");
        assert_eq!(slides[1].text, "Last item");
    }
}
