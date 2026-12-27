use crate::{
    HostResult,
    files::{STREAM_CHUNK, TIMEOUT, Transfer},
};
use aes::Aes128;
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use ruzstd::decoding::StreamingDecoder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    path::Path,
    time::Instant,
};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

const INST_NCA: u8 = 18;
const INST_NCA_DONE: u8 = 19;
const INST_TICKET: u8 = 20;
const INST_CNMT: u8 = 21;
const INST_ABORT: u8 = 22;
const INST_LIST: u8 = 23;

const NCZ_NORMAL_SIZE: u64 = 0x4000;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Storage {
    Nand = 4, // NcmStorageId_BuiltInUser
    Sd = 5,   // NcmStorageId_SdCard
}

impl Storage {
    pub fn parse(s: &str) -> HostResult<Self> {
        match s.to_ascii_lowercase().as_str() {
            "sd" | "sdcard" => Ok(Self::Sd),
            "nand" | "internal" | "user" => Ok(Self::Nand),
            other => Err(format!("unknown storage {other:?} (use 'sd' or 'nand')").into()),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Sd => "sd",
            Self::Nand => "nand",
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    offset: u64,
    size: u64,
}

fn read_exact_at<R: Read + Seek>(r: &mut R, offset: u64, buf: &mut [u8]) -> HostResult<()> {
    r.seek(SeekFrom::Start(offset))?;
    r.read_exact(buf)?;
    Ok(())
}

fn parse_fs0<R: Read + Seek>(r: &mut R, base: u64, hfs0: bool) -> HostResult<Vec<Entry>> {
    let mut hdr = [0u8; 16];
    read_exact_at(r, base, &mut hdr)?;
    let magic = if hfs0 { b"HFS0" } else { b"PFS0" };
    if &hdr[0..4] != magic {
        return Err(format!("expected {} header", std::str::from_utf8(magic)?).into());
    }
    let count = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let str_size = u32::from_le_bytes(hdr[8..12].try_into()?) as usize;
    if count == 0 || count > 4096 || str_size > 1024 * 1024 {
        return Err("invalid archive table size".into());
    }
    let entry_sz = if hfs0 { 64 } else { 24 };
    let mut table = vec![0u8; count * entry_sz];
    r.read_exact(&mut table)?;
    let mut strings = vec![0u8; str_size];
    r.read_exact(&mut strings)?;
    let data_base = base
        .checked_add(16 + (table.len() + strings.len()) as u64)
        .ok_or("archive offset overflow")?;

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = &table[i * entry_sz..(i + 1) * entry_sz];
        let rel_off = u64::from_le_bytes(e[0..8].try_into()?);
        let size = u64::from_le_bytes(e[8..16].try_into()?);
        let name_off = u32::from_le_bytes(e[16..20].try_into()?) as usize;
        let tail = strings.get(name_off..).ok_or("bad archive string offset")?;
        let end = tail
            .iter()
            .position(|&b| b == 0)
            .ok_or("unterminated archive name")?;
        let name = std::str::from_utf8(&tail[..end])?.to_string();
        out.push(Entry {
            name,
            offset: data_base
                .checked_add(rel_off)
                .ok_or("entry offset overflow")?,
            size,
        });
    }
    Ok(out)
}

fn parse_container<R: Read + Seek>(r: &mut R) -> HostResult<Vec<Entry>> {
    let mut magic = [0u8; 4];
    read_exact_at(r, 0, &mut magic)?;
    if &magic == b"PFS0" {
        return parse_fs0(r, 0, false);
    }
    let mut xci = [0u8; 0x140];
    read_exact_at(r, 0, &mut xci)?;
    if &xci[0x100..0x104] == b"HEAD" {
        let root_off = u64::from_le_bytes(xci[0x130..0x138].try_into()?);
        let root = parse_fs0(r, root_off, true)?;
        let secure = root
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case("secure"))
            .ok_or("XCI missing secure partition")?;
        return parse_fs0(r, secure.offset, true);
    }
    Err("unsupported container format (expected NSP/NSZ PFS0 or XCI/XCZ HEAD)".into())
}

#[derive(Clone)]
struct NczSection {
    offset: u64,
    size: u64,
    crypto_type: u64,
    key: [u8; 16],
    counter: [u8; 16],
}

fn apply_ncz_crypto(sections: &[NczSection], nca_pos: u64, buf: &mut [u8]) {
    let buf_end = nca_pos + buf.len() as u64;
    for s in sections {
        if s.crypto_type != 3 && s.crypto_type != 4 {
            continue;
        }
        let s_end = s.offset.saturating_add(s.size);
        let start = nca_pos.max(s.offset);
        let end = buf_end.min(s_end);
        if start >= end {
            continue;
        }
        let mut iv = [0u8; 16];
        iv[0..8].copy_from_slice(&s.counter[0..8]);
        iv[8..16].copy_from_slice(&(start >> 4).to_be_bytes());
        let mut cipher = Aes128Ctr::new((&s.key).into(), (&iv).into());
        let skip = (start & 15) as usize;
        if skip != 0 {
            cipher.seek(skip);
        }
        let lo = (start - nca_pos) as usize;
        let hi = (end - nca_pos) as usize;
        cipher.apply_keystream(&mut buf[lo..hi]);
    }
}

enum NczPayload<R: Read> {
    Solid(Box<StreamingDecoder<std::io::Chain<Cursor<[u8; 8]>, R>, ruzstd::decoding::FrameDecoder>>),
    Blocks {
        reader: R,
        block_size: usize,
        decompressed_size: u64,
        sizes: Vec<u32>,
        index: usize,
        buf: Vec<u8>,
        pos: usize,
    },
}

struct NczStream<R: Read> {
    header: [u8; NCZ_NORMAL_SIZE as usize],
    header_sent: usize,
    sections: Vec<NczSection>,
    total_size: u64,
    nca_pos: u64,
    payload: NczPayload<R>,
}

impl<R: Read> NczStream<R> {
    fn new(mut r: R) -> HostResult<Self> {
        let mut header = [0u8; NCZ_NORMAL_SIZE as usize];
        r.read_exact(&mut header)?;

        let mut shdr = [0u8; 16];
        r.read_exact(&mut shdr)?;
        if &shdr[0..8] != b"NCZSECTN" {
            return Err("invalid NCZ: missing NCZSECTN header".into());
        }
        let count = u64::from_le_bytes(shdr[8..16].try_into()?) as usize;
        if count == 0 || count > 4096 {
            return Err("invalid NCZ section count".into());
        }
        let mut sections = Vec::with_capacity(count);
        let mut total_size = NCZ_NORMAL_SIZE;
        for _ in 0..count {
            let mut raw = [0u8; 64];
            r.read_exact(&mut raw)?;
            let offset = u64::from_le_bytes(raw[0..8].try_into()?);
            let size = u64::from_le_bytes(raw[8..16].try_into()?);
            let crypto_type = u64::from_le_bytes(raw[16..24].try_into()?);
            let mut key = [0u8; 16];
            let mut counter = [0u8; 16];
            key.copy_from_slice(&raw[32..48]);
            counter.copy_from_slice(&raw[48..64]);
            total_size = total_size.max(offset.checked_add(size).ok_or("NCZ size overflow")?);
            sections.push(NczSection {
                offset,
                size,
                crypto_type,
                key,
                counter,
            });
        }

        // Peek 8 bytes to distinguish optional NCZBLOCK header from a solid zstd stream.
        let mut peek = [0u8; 8];
        r.read_exact(&mut peek)?;
        let payload = if &peek == b"NCZBLOCK" {
            let mut bh = [0u8; 16];
            r.read_exact(&mut bh)?;
            let version = bh[0];
            let btype = bh[1];
            let exp = bh[3];
            let total_blocks = u32::from_le_bytes(bh[4..8].try_into()?) as usize;
            let decompressed_size = u64::from_le_bytes(bh[8..16].try_into()?);
            if version != 2 || btype != 1 || !(14..=26).contains(&exp) || total_blocks == 0 {
                return Err("unsupported NCZBLOCK header".into());
            }
            let block_size = 1usize << exp;
            let mut sizes = Vec::with_capacity(total_blocks);
            for _ in 0..total_blocks {
                let mut b = [0u8; 4];
                r.read_exact(&mut b)?;
                sizes.push(u32::from_le_bytes(b));
            }
            total_size = NCZ_NORMAL_SIZE
                .checked_add(decompressed_size)
                .ok_or("NCZBLOCK size overflow")?;
            NczPayload::Blocks {
                reader: r,
                block_size,
                decompressed_size,
                sizes,
                index: 0,
                buf: Vec::new(),
                pos: 0,
            }
        } else {
            let chained = Cursor::new(peek).chain(r);
            let dec = StreamingDecoder::new(chained)
                .map_err(|e| format!("failed to initialize NCZ zstd decoder: {e}"))?;
            NczPayload::Solid(Box::new(dec))
        };

        Ok(Self {
            header,
            header_sent: 0,
            sections,
            total_size,
            nca_pos: 0,
            payload,
        })
    }

    fn read_next_chunk(&mut self, out: &mut [u8]) -> HostResult<usize> {
        if self.nca_pos >= self.total_size {
            return Ok(0);
        }
        let rem = (self.total_size - self.nca_pos) as usize;
        let target = out.len().min(rem);
        let mut filled = 0;

        if self.header_sent < self.header.len() {
            let n = (self.header.len() - self.header_sent).min(target);
            out[..n].copy_from_slice(&self.header[self.header_sent..self.header_sent + n]);
            self.header_sent += n;
            self.nca_pos += n as u64;
            filled += n;
            if filled == target {
                return Ok(filled);
            }
        }

        let body_start_nca = self.nca_pos;
        let body_slice = &mut out[filled..target];
        let mut got = 0;
        while got < body_slice.len() {
            let n = match &mut self.payload {
                NczPayload::Solid(dec) => dec.read(&mut body_slice[got..])?,
                NczPayload::Blocks {
                    reader,
                    block_size,
                    decompressed_size,
                    sizes,
                    index,
                    buf,
                    pos,
                } => {
                    if *pos >= buf.len() {
                        if *index >= sizes.len() {
                            0
                        } else {
                            let comp_sz = sizes[*index] as usize;
                            let mut expected = *block_size;
                            if *index + 1 == sizes.len() {
                                let tail = (*decompressed_size % (*block_size as u64)) as usize;
                                if tail != 0 {
                                    expected = tail;
                                }
                            }
                            let mut comp = vec![0u8; comp_sz];
                            reader.read_exact(&mut comp)?;
                            if comp_sz < expected {
                                let mut dec = StreamingDecoder::new(Cursor::new(&comp))
                                    .map_err(|e| format!("NCZBLOCK zstd error: {e}"))?;
                                buf.clear();
                                buf.reserve(expected);
                                dec.read_to_end(buf)?;
                                if buf.len() != expected {
                                    return Err("NCZBLOCK decompressed size mismatch".into());
                                }
                            } else {
                                *buf = comp;
                            }
                            *pos = 0;
                            *index += 1;
                            buf.len()
                        }
                    } else {
                        buf.len() - *pos
                    }
                    .min(body_slice.len() - got)
                }
            };
            if let NczPayload::Blocks { buf, pos, .. } = &mut self.payload {
                if n > 0 {
                    body_slice[got..got + n].copy_from_slice(&buf[*pos..*pos + n]);
                    *pos += n;
                }
            }
            if n == 0 {
                return Err("unexpected EOF while decompressing NCZ".into());
            }
            got += n;
        }

        apply_ncz_crypto(&self.sections, body_start_nca, body_slice);
        self.nca_pos += got as u64;
        Ok(filled + got)
    }
}

fn parse_content_id(name: &str) -> Option<[u8; 16]> {
    let hex = name.get(..32)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        id[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(id)
}

fn meta_type_name(t: u8) -> &'static str {
    match t {
        0x80 => "Application",
        0x81 => "Patch",
        0x82 => "AddOnContent",
        0x84 => "DataPatch",
        _ => "Other",
    }
}

fn open_installer() -> HostResult<Transfer> {
    let tx = Transfer::open(true)?;
    if tx.usb.status()?["install"] != true {
        return Err("update NX Connect to a build with game installation first".into());
    }
    Ok(tx)
}

fn stream_nca_entry(
    tx: &mut Transfer,
    file: &mut File,
    entry: &Entry,
    storage: Storage,
    cid: [u8; 16],
) -> HostResult<(bool, u64)> {
    enum Source<'a> {
        Raw(&'a mut File),
        Ncz(NczStream<std::io::Take<&'a mut File>>),
    }

    let lower = entry.name.to_ascii_lowercase();
    let is_ncz = lower.ends_with(".ncz");
    file.seek(SeekFrom::Start(entry.offset))?;

    let (mut src, nca_size) = if is_ncz {
        let dec = NczStream::new(file.take(entry.size))?;
        let sz = dec.total_size;
        (Source::Ncz(dec), sz)
    } else {
        (Source::Raw(file), entry.size)
    };

    let mut req = [0u8; 25];
    req[0] = storage as u8;
    req[1..17].copy_from_slice(&cid);
    req[17..25].copy_from_slice(&nca_size.to_le_bytes());

    let rep = tx.control(INST_NCA, 0, &req)?;
    if rep.len() != 1 {
        return Err("invalid INST_NCA reply".into());
    }
    if rep[0] == 1 {
        return Ok((true, nca_size)); // Already installed on Switch with matching size.
    }

    let mut sha = Sha256::new();
    let mut buf = vec![0u8; STREAM_CHUNK];
    let mut sent = 0u64;
    let stream_res: HostResult<()> = (|| {
        while sent < nca_size {
            let want = ((nca_size - sent) as usize).min(STREAM_CHUNK);
            let n = match &mut src {
                Source::Ncz(dec) => dec.read_next_chunk(&mut buf[..want])?,
                Source::Raw(f) => {
                    f.read_exact(&mut buf[..want])?;
                    want
                }
            };
            if n != want {
                return Err("short NCA read while streaming".into());
            }
            tx.usb.send(&buf[..n], TIMEOUT)?;
            sha.update(&buf[..n]);
            sent += n as u64;
        }
        let hash = sha.finalize();
        // A content ID is the first half of the file's own hash.
        if hash[..16] != cid {
            return Err(format!("{} is damaged or was modified, so it was not installed", entry.name).into());
        }
        tx.control(INST_NCA_DONE, 0, &hash)?;
        Ok(())
    })();

    if let Err(err) = stream_res {
        let _ = tx.control(INST_ABORT, 0, &[]);
        return Err(err);
    }
    Ok((false, nca_size))
}

pub fn install_title(path: &Path, storage: Storage) -> HostResult<Value> {
    let started = Instant::now();
    let mut file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err("expected a regular NSP/NSZ/XCI/XCZ file".into());
    }
    let entries = parse_container(&mut file)?;

    let mut ncas = Vec::new();
    let mut cnmts = Vec::new();
    let mut tiks: HashMap<String, Entry> = HashMap::new();
    let mut certs: HashMap<String, Entry> = HashMap::new();

    for e in entries {
        let lower = e.name.to_ascii_lowercase();
        if lower.ends_with(".cnmt.nca") || lower.ends_with(".cnmt.ncz") {
            let cid = parse_content_id(&e.name)
                .ok_or_else(|| format!("invalid CNMT content ID in {:?}", e.name))?;
            cnmts.push((cid, e.clone()));
            ncas.push((cid, e));
        } else if lower.ends_with(".nca") || lower.ends_with(".ncz") {
            let cid = parse_content_id(&e.name)
                .ok_or_else(|| format!("invalid NCA content ID in {:?}", e.name))?;
            ncas.push((cid, e));
        } else if let Some(stem) = lower.strip_suffix(".tik") {
            tiks.insert(stem.to_string(), e);
        } else if let Some(stem) = lower.strip_suffix(".cert") {
            certs.insert(stem.to_string(), e);
        }
    }

    if cnmts.is_empty() {
        return Err("no .cnmt.nca or .cnmt.ncz metadata found in package".into());
    }

    let mut tx = open_installer()?;
    let mut ncas_installed = 0usize;
    let mut ncas_skipped = 0usize;
    let mut bytes_streamed = 0u64;
    let mut cnmt_sizes: HashMap<[u8; 16], u64> = HashMap::new();

    for (cid, entry) in &ncas {
        let (skipped, size) = stream_nca_entry(&mut tx, &mut file, entry, storage, *cid)?;
        if skipped {
            ncas_skipped += 1;
        } else {
            ncas_installed += 1;
            bytes_streamed += size;
        }
        cnmt_sizes.insert(*cid, size);
    }

    let mut tickets_imported = 0usize;
    let fallback_cert = if certs.len() == 1 {
        certs.values().next().cloned()
    } else {
        None
    };
    for (stem, tik_entry) in &tiks {
        let cert_entry = certs
            .get(stem)
            .or(fallback_cert.as_ref())
            .ok_or_else(|| format!("missing .cert matching ticket {stem}.tik"))?;
        if tik_entry.size > 2048 || cert_entry.size > 3072 {
            return Err("ticket or cert exceeds control packet limit".into());
        }
        let mut payload = Vec::with_capacity(8 + (tik_entry.size + cert_entry.size) as usize);
        payload.extend_from_slice(&(tik_entry.size as u32).to_le_bytes());
        payload.extend_from_slice(&(cert_entry.size as u32).to_le_bytes());
        let mut tik = vec![0u8; tik_entry.size as usize];
        let mut cert = vec![0u8; cert_entry.size as usize];
        read_exact_at(&mut file, tik_entry.offset, &mut tik)?;
        read_exact_at(&mut file, cert_entry.offset, &mut cert)?;
        payload.extend_from_slice(&tik);
        payload.extend_from_slice(&cert);
        tx.control(INST_TICKET, 0, &payload)?;
        tickets_imported += 1;
    }

    let mut titles = Vec::new();
    for (cid, _) in &cnmts {
        let size = *cnmt_sizes.get(cid).ok_or("missing CNMT size")?;
        let mut req = [0u8; 25];
        req[0] = storage as u8;
        req[1..17].copy_from_slice(cid);
        req[17..25].copy_from_slice(&size.to_le_bytes());
        let rep = tx.control(INST_CNMT, 0, &req)?;
        if rep.len() != 15 {
            return Err("invalid INST_CNMT reply".into());
        }
        let title_id = u64::from_le_bytes(rep[0..8].try_into()?);
        let version = u32::from_le_bytes(rep[8..12].try_into()?);
        let meta_type = rep[12];
        let contents = u16::from_le_bytes(rep[13..15].try_into()?);
        titles.push(json!({
            "title_id": format!("{title_id:016x}"),
            "version": version,
            "type": meta_type_name(meta_type),
            "contents": contents
        }));
    }

    Ok(json!({
        "ok": true,
        "storage": storage.label(),
        "titles": titles,
        "ncas_installed": ncas_installed,
        "ncas_skipped": ncas_skipped,
        "bytes_streamed": bytes_streamed,
        "tickets_imported": tickets_imported,
        "elapsed_ms": started.elapsed().as_millis() as u64
    }))
}

pub fn list_titles() -> HostResult<Value> {
    let mut tx = open_installer()?;
    let paged = tx.usb.status()?["title_pages"] == true;
    collect_titles(paged, |data| Ok(tx.control(INST_LIST, 0, data)?.to_vec()))
}

fn collect_titles(paged: bool, mut page: impl FnMut(&[u8]) -> HostResult<Vec<u8>>) -> HostResult<Value> {
    let mut titles = Vec::new();
    let mut body = page(&[])?;
    while !body.is_empty() {
        if !body.len().is_multiple_of(16) {
            return Err("invalid title list reply".into());
        }
        for rec in body.chunks_exact(16) {
            let id = u64::from_le_bytes(rec[0..8].try_into()?);
            titles.push(json!({
                "title_id": format!("{id:016x}"),
                "record_type": rec[8]
            }));
        }
        if !paged {
            break;
        }
        body = page(&(titles.len() as u32).to_le_bytes())?;
    }
    // Modules before 0.3.3 stop at 128 without saying so.
    let truncated = !paged && titles.len() == 128;
    Ok(json!({"count": titles.len(), "truncated": truncated, "titles": titles}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_titles_past_the_first_page() {
        let serve = |total: usize| {
            move |data: &[u8]| -> HostResult<Vec<u8>> {
                let first = if data.is_empty() { 0 } else { u32::from_le_bytes(data.try_into()?) as usize };
                let ids = (first..total).take(128);
                Ok(ids.flat_map(|i| [(i as u64).to_le_bytes(), [3, 0, 0, 0, 0, 0, 0, 0]].concat()).collect())
            }
        };
        for total in [0, 1, 128, 129, 300] {
            let all = collect_titles(true, serve(total)).unwrap();
            assert_eq!((&all["count"], &all["truncated"]), (&json!(total), &json!(false)));
            let ids: Vec<_> = all["titles"].as_array().unwrap().iter().map(|t| t["title_id"].clone()).collect();
            assert_eq!(ids, (0..total).map(|i| json!(format!("{i:016x}"))).collect::<Vec<_>>());
            let old = collect_titles(false, serve(total)).unwrap();
            assert_eq!((&old["count"], &old["truncated"]), (&json!(total.min(128)), &json!(total >= 128)));
        }
        assert!(collect_titles(true, |_| Ok(vec![0; 17])).is_err());
    }

    fn zstd_raw_frame(data: &[u8]) -> Vec<u8> {
        // Minimal valid Zstd frame containing a single uncompressed raw block.
        assert!(data.len() < 1 << 20);
        let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20]; // Magic + single-segment 1-byte FCS? Use 4-byte FCS:
        out[4] = 0xa0; // Single_Segment_Flag | FCS_Field_Size=2 (4 bytes)
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        let bh: u32 = 1 | ((data.len() as u32) << 3); // Last_Block=1, Block_Type=0 (Raw)
        out.extend_from_slice(&bh.to_le_bytes()[0..3]);
        out.extend_from_slice(data);
        out
    }

    fn build_fs0(files: &[(&str, &[u8])], hfs0: bool) -> Vec<u8> {
        let mut strings = Vec::new();
        let mut name_offs = Vec::new();
        for (name, _) in files {
            name_offs.push(strings.len() as u32);
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
        }
        while !strings.len().is_multiple_of(16) {
            strings.push(0);
        }
        let mut out = Vec::new();
        out.extend_from_slice(if hfs0 { b"HFS0" } else { b"PFS0" });
        out.extend_from_slice(&(files.len() as u32).to_le_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut off = 0u64;
        for ((_, data), noff) in files.iter().zip(name_offs) {
            out.extend_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(&noff.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            if hfs0 {
                out.extend_from_slice(&[0u8; 40]);
            }
            off += data.len() as u64;
        }
        out.extend_from_slice(&strings);
        for (_, data) in files {
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn parses_nsp_and_xci_containers() {
        let nsp = build_fs0(
            &[
                ("0123456789abcdef0123456789abcdef.cnmt.nca", b"meta"),
                ("fedcba9876543210fedcba9876543210.nca", b"payload"),
            ],
            false,
        );
        let mut cur = Cursor::new(nsp);
        let entries = parse_container(&mut cur).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].size, 7);
        let mut got = vec![0u8; 7];
        read_exact_at(&mut cur, entries[1].offset, &mut got).unwrap();
        assert_eq!(&got, b"payload");
        assert!(parse_content_id(&entries[0].name).is_some());

        // Synthetic XCI with HEAD -> root HFS0 -> secure HFS0.
        let secure = build_fs0(&[("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.nca", b"xci-data")], true);
        let root = build_fs0(&[("secure", &secure)], true);
        let mut xci = vec![0u8; 0x200];
        xci[0x100..0x104].copy_from_slice(b"HEAD");
        xci[0x130..0x138].copy_from_slice(&0x200u64.to_le_bytes());
        xci.extend_from_slice(&root);
        let mut xcur = Cursor::new(xci);
        let xentries = parse_container(&mut xcur).unwrap();
        assert_eq!(xentries.len(), 1);
        let mut xgot = vec![0u8; 8];
        read_exact_at(&mut xcur, xentries[0].offset, &mut xgot).unwrap();
        assert_eq!(&xgot, b"xci-data");
    }

    #[test]
    fn decompresses_and_reencrypts_solid_and_block_ncz() {
        let header = [0x42u8; NCZ_NORMAL_SIZE as usize];
        let key = [0x11u8; 16];
        let mut counter = [0u8; 16];
        counter[0..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let plain: Vec<u8> = (0..500u32).map(|i| (i & 0xff) as u8).collect();

        // Build expected re-encrypted NCA body: first 100 bytes plaintext, next 400 bytes AES-CTR.
        let mut expected = Vec::with_capacity(header.len() + plain.len());
        expected.extend_from_slice(&header);
        expected.extend_from_slice(&plain[..100]);
        let mut enc_part = plain[100..].to_vec();
        let sec2_off = NCZ_NORMAL_SIZE + 100;
        let mut iv = [0u8; 16];
        iv[0..8].copy_from_slice(&counter[0..8]);
        iv[8..16].copy_from_slice(&(sec2_off >> 4).to_be_bytes());
        let mut cipher = Aes128Ctr::new((&key).into(), (&iv).into());
        cipher.seek((sec2_off & 15) as usize);
        cipher.apply_keystream(&mut enc_part);
        expected.extend_from_slice(&enc_part);

        let build_sections = |out: &mut Vec<u8>| {
            out.extend_from_slice(&header);
            out.extend_from_slice(b"NCZSECTN");
            out.extend_from_slice(&2u64.to_le_bytes());
            // Section 0: plaintext [0x4000..0x4064)
            out.extend_from_slice(&NCZ_NORMAL_SIZE.to_le_bytes());
            out.extend_from_slice(&100u64.to_le_bytes());
            out.extend_from_slice(&1u64.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
            out.extend_from_slice(&[0u8; 32]);
            // Section 1: AES-CTR [0x4064..0x41f4)
            out.extend_from_slice(&sec2_off.to_le_bytes());
            out.extend_from_slice(&400u64.to_le_bytes());
            out.extend_from_slice(&3u64.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
            out.extend_from_slice(&key);
            out.extend_from_slice(&counter);
        };

        // 1. Solid NCZ stream read in odd 73-byte chunks (exercises unaligned CTR & section boundaries).
        let mut solid = Vec::new();
        build_sections(&mut solid);
        solid.extend_from_slice(&zstd_raw_frame(&plain));
        let mut stream = NczStream::new(Cursor::new(solid)).unwrap();
        assert_eq!(stream.total_size as usize, expected.len());
        let mut got = Vec::new();
        let mut chunk = [0u8; 73];
        loop {
            let n = stream.read_next_chunk(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(got, expected);

        // 2. NCZBLOCK mode (1 raw uncompressed block since comp_sz == expected).
        let mut blocked = Vec::new();
        build_sections(&mut blocked);
        blocked.extend_from_slice(b"NCZBLOCK");
        blocked.extend_from_slice(&[2, 1, 0, 14]); // v2, type 1, block_size = 16 KiB
        blocked.extend_from_slice(&1u32.to_le_bytes());
        blocked.extend_from_slice(&(plain.len() as u64).to_le_bytes());
        blocked.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        blocked.extend_from_slice(&plain);
        let mut bstream = NczStream::new(Cursor::new(blocked)).unwrap();
        let mut bgot = Vec::new();
        loop {
            let n = bstream.read_next_chunk(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            bgot.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(bgot, expected);
    }
}
