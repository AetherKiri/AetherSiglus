use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};

use crate::runtime::globals::SaveSlotState;

pub const SAVE_APPEND_DIR_MAX_LEN: usize = 256;
pub const SAVE_APPEND_NAME_MAX_LEN: usize = 256;
pub const SAVE_TITLE_MAX_LEN: usize = 256;
pub const SAVE_MESSAGE_MAX_LEN: usize = 256;
pub const SAVE_FULL_MESSAGE_MAX_LEN: usize = 256;
pub const SAVE_COMMENT_MAX_LEN: usize = 256;
pub const SAVE_COMMENT2_MAX_LEN: usize = 256;
pub const SAVE_FLAG_MAX_CNT: usize = 256;

const SAVE_FIXED_STRING_CNT: usize = 7;
pub const SAVE_HEADER_SIZE: usize =
    10 * 4 + SAVE_FIXED_STRING_CNT * 256 * 2 + SAVE_FLAG_MAX_CNT * 4 + 4;
pub const GLOBAL_SAVE_HEADER_SIZE: usize = 12;
pub const CONFIG_SAVE_HEADER_SIZE: usize = 12;
pub const READ_SAVE_HEADER_SIZE: usize = 16;

// Older Aether builds could create this exact header-only payload when a
// SET_SAVE_COMMENT / SET_SAVE_VALUE command targeted an empty slot. A real
// local save always has a timestamp and a non-empty native local stream.
const METADATA_ONLY_PLACEHOLDER_PACKED_SIZE: i32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveKind {
    Normal,
    Quick,
    End,
}

#[derive(Debug, Clone)]
pub struct OriginalSaveHeader {
    pub major_version: i32,
    pub minor_version: i32,
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub weekday: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    pub millisecond: i32,
    pub append_dir: String,
    pub append_name: String,
    pub title: String,
    pub message: String,
    pub full_message: String,
    pub comment: String,
    pub comment2: String,
    pub flag: [i32; SAVE_FLAG_MAX_CNT],
    pub data_size: i32,
}

impl Default for OriginalSaveHeader {
    fn default() -> Self {
        Self {
            major_version: 1,
            minor_version: 0,
            year: 0,
            month: 0,
            day: 0,
            weekday: 0,
            hour: 0,
            minute: 0,
            second: 0,
            millisecond: 0,
            append_dir: String::new(),
            append_name: String::new(),
            title: String::new(),
            message: String::new(),
            full_message: String::new(),
            comment: String::new(),
            comment2: String::new(),
            flag: [0; SAVE_FLAG_MAX_CNT],
            data_size: 0,
        }
    }
}

impl OriginalSaveHeader {
    pub fn from_slot(slot: &SaveSlotState, packed_size: usize) -> Self {
        let mut flag = [0i32; SAVE_FLAG_MAX_CNT];
        for (idx, dst) in flag.iter_mut().enumerate() {
            *dst = slot.values.get(&(idx as i32)).copied().unwrap_or(0) as i32;
        }
        Self {
            major_version: 1,
            minor_version: 0,
            year: slot.year as i32,
            month: slot.month as i32,
            day: slot.day as i32,
            weekday: slot.weekday as i32,
            hour: slot.hour as i32,
            minute: slot.minute as i32,
            second: slot.second as i32,
            millisecond: slot.millisecond as i32,
            append_dir: slot.append_dir.clone(),
            append_name: slot.append_name.clone(),
            title: slot.title.clone(),
            message: slot.message.clone(),
            full_message: slot.full_message.clone(),
            comment: slot.comment.clone(),
            comment2: String::new(),
            flag,
            data_size: packed_size as i32,
        }
    }

    pub fn to_slot(&self) -> SaveSlotState {
        let mut slot = SaveSlotState::default();
        let metadata_only_placeholder = self.data_size == METADATA_ONLY_PLACEHOLDER_PACKED_SIZE
            && self.year == 0
            && self.month == 0
            && self.day == 0
            && self.hour == 0
            && self.minute == 0
            && self.second == 0
            && self.millisecond == 0;
        slot.exist =
            self.major_version == 1 && self.minor_version == 0 && !metadata_only_placeholder;
        slot.year = self.year as i64;
        slot.month = self.month as i64;
        slot.day = self.day as i64;
        slot.weekday = self.weekday as i64;
        slot.hour = self.hour as i64;
        slot.minute = self.minute as i64;
        slot.second = self.second as i64;
        slot.millisecond = self.millisecond as i64;
        slot.append_dir = self.append_dir.clone();
        slot.append_name = self.append_name.clone();
        slot.title = self.title.clone();
        slot.message = self.message.clone();
        slot.full_message = self.full_message.clone();
        slot.comment = self.comment.clone();
        for (idx, value) in self.flag.iter().enumerate() {
            if *value != 0 {
                slot.values.insert(idx as i32, *value as i64);
            }
        }
        slot
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < SAVE_HEADER_SIZE {
            bail!(
                "save header too short: {} < {}",
                bytes.len(),
                SAVE_HEADER_SIZE
            );
        }
        let mut rd = Reader::new(bytes);
        let major_version = rd.i32()?;
        let minor_version = rd.i32()?;
        let year = rd.i32()?;
        let month = rd.i32()?;
        let day = rd.i32()?;
        let weekday = rd.i32()?;
        let hour = rd.i32()?;
        let minute = rd.i32()?;
        let second = rd.i32()?;
        let millisecond = rd.i32()?;
        let append_dir = rd.utf16_fixed(SAVE_APPEND_DIR_MAX_LEN)?;
        let append_name = rd.utf16_fixed(SAVE_APPEND_NAME_MAX_LEN)?;
        let title = rd.utf16_fixed(SAVE_TITLE_MAX_LEN)?;
        let message = rd.utf16_fixed(SAVE_MESSAGE_MAX_LEN)?;
        let full_message = rd.utf16_fixed(SAVE_FULL_MESSAGE_MAX_LEN)?;
        let comment = rd.utf16_fixed(SAVE_COMMENT_MAX_LEN)?;
        let comment2 = rd.utf16_fixed(SAVE_COMMENT2_MAX_LEN)?;
        let mut flag = [0i32; SAVE_FLAG_MAX_CNT];
        for dst in &mut flag {
            *dst = rd.i32()?;
        }
        let data_size = rd.i32()?;
        Ok(Self {
            major_version,
            minor_version,
            year,
            month,
            day,
            weekday,
            hour,
            minute,
            second,
            millisecond,
            append_dir,
            append_name,
            title,
            message,
            full_message,
            comment,
            comment2,
            flag,
            data_size,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SAVE_HEADER_SIZE);
        push_i32(&mut out, self.major_version);
        push_i32(&mut out, self.minor_version);
        push_i32(&mut out, self.year);
        push_i32(&mut out, self.month);
        push_i32(&mut out, self.day);
        push_i32(&mut out, self.weekday);
        push_i32(&mut out, self.hour);
        push_i32(&mut out, self.minute);
        push_i32(&mut out, self.second);
        push_i32(&mut out, self.millisecond);
        push_utf16_fixed(&mut out, &self.append_dir, SAVE_APPEND_DIR_MAX_LEN);
        push_utf16_fixed(&mut out, &self.append_name, SAVE_APPEND_NAME_MAX_LEN);
        push_utf16_fixed(&mut out, &self.title, SAVE_TITLE_MAX_LEN);
        push_utf16_fixed(&mut out, &self.message, SAVE_MESSAGE_MAX_LEN);
        push_utf16_fixed(&mut out, &self.full_message, SAVE_FULL_MESSAGE_MAX_LEN);
        push_utf16_fixed(&mut out, &self.comment, SAVE_COMMENT_MAX_LEN);
        push_utf16_fixed(&mut out, &self.comment2, SAVE_COMMENT2_MAX_LEN);
        for v in &self.flag {
            push_i32(&mut out, *v);
        }
        push_i32(&mut out, self.data_size);
        debug_assert_eq!(out.len(), SAVE_HEADER_SIZE);
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginalGlobalSaveHeader {
    pub major_version: i32,
    pub minor_version: i32,
    pub global_data_size: i32,
}

impl OriginalGlobalSaveHeader {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < GLOBAL_SAVE_HEADER_SIZE {
            bail!(
                "global save header too short: {} < {}",
                bytes.len(),
                GLOBAL_SAVE_HEADER_SIZE
            );
        }
        let mut rd = Reader::new(bytes);
        Ok(Self {
            major_version: rd.i32()?,
            minor_version: rd.i32()?,
            global_data_size: rd.i32()?,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(GLOBAL_SAVE_HEADER_SIZE);
        push_i32(&mut out, self.major_version);
        push_i32(&mut out, self.minor_version);
        push_i32(&mut out, self.global_data_size);
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginalConfigSaveHeader {
    pub major_version: i32,
    pub minor_version: i32,
    pub config_data_size: i32,
}

impl OriginalConfigSaveHeader {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < CONFIG_SAVE_HEADER_SIZE {
            bail!(
                "config save header too short: {} < {}",
                bytes.len(),
                CONFIG_SAVE_HEADER_SIZE
            );
        }
        let mut rd = Reader::new(bytes);
        Ok(Self {
            major_version: rd.i32()?,
            minor_version: rd.i32()?,
            config_data_size: rd.i32()?,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CONFIG_SAVE_HEADER_SIZE);
        push_i32(&mut out, self.major_version);
        push_i32(&mut out, self.minor_version);
        push_i32(&mut out, self.config_data_size);
        out
    }
}

#[derive(Debug, Clone)]
pub struct OriginalLocalSaveEnvelope {
    pub save_id: [u16; 7],
    pub append_dir: String,
    pub append_name: String,
    pub title: String,
    pub message: String,
    pub full_message: String,
    pub local_stream: Vec<u8>,
    pub local_ex_stream: Vec<u8>,
    pub sel_saves: Vec<OriginalLocalSaveEnvelope>,
}

impl OriginalLocalSaveEnvelope {
    pub fn from_slot_with_streams(
        slot: &SaveSlotState,
        local_stream: Vec<u8>,
        local_ex_stream: Vec<u8>,
    ) -> Self {
        Self {
            save_id: save_id_from_slot(slot),
            append_dir: slot.append_dir.clone(),
            append_name: slot.append_name.clone(),
            title: slot.title.clone(),
            message: slot.message.clone(),
            full_message: slot.full_message.clone(),
            local_stream,
            local_ex_stream,
            sel_saves: Vec::new(),
        }
    }

    pub fn empty_from_slot(slot: &SaveSlotState) -> Self {
        Self::from_slot_with_streams(slot, Vec::new(), Vec::new())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_envelope(&mut out, self, true);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut rd = Reader::new(bytes);
        read_envelope(&mut rd, true)
    }
}

fn save_id_from_slot(slot: &SaveSlotState) -> [u16; 7] {
    fn w(v: i64) -> u16 {
        v.clamp(0, u16::MAX as i64) as u16
    }
    [
        w(slot.year),
        w(slot.month),
        w(slot.day),
        w(slot.hour),
        w(slot.minute),
        w(slot.second),
        w(slot.millisecond),
    ]
}

fn write_envelope(out: &mut Vec<u8>, env: &OriginalLocalSaveEnvelope, include_sel_saves: bool) {
    for v in env.save_id {
        push_u16(out, v);
    }
    push_str_len(out, &env.append_dir);
    push_str_len(out, &env.append_name);
    push_str_len(out, &env.title);
    push_str_len(out, &env.message);
    push_str_len(out, &env.full_message);
    push_i32(out, env.local_stream.len() as i32);
    out.extend_from_slice(&env.local_stream);
    push_i32(out, env.local_ex_stream.len() as i32);
    out.extend_from_slice(&env.local_ex_stream);
    if include_sel_saves {
        push_i32(out, env.sel_saves.len() as i32);
        for child in &env.sel_saves {
            write_envelope(out, child, false);
        }
    }
}

fn read_envelope(
    rd: &mut Reader<'_>,
    include_sel_saves: bool,
) -> Result<OriginalLocalSaveEnvelope> {
    let mut save_id = [0u16; 7];
    for dst in &mut save_id {
        *dst = rd.u16()?;
    }
    let append_dir = rd.str_len()?;
    let append_name = rd.str_len()?;
    let title = rd.str_len()?;
    let message = rd.str_len()?;
    let full_message = rd.str_len()?;
    let local_size = rd.i32()?.max(0) as usize;
    let local_stream = rd.take(local_size)?.to_vec();
    let local_ex_size = rd.i32()?.max(0) as usize;
    let local_ex_stream = rd.take(local_ex_size)?.to_vec();
    let mut sel_saves = Vec::new();
    if include_sel_saves {
        let sel_save_cnt = rd.i32()?.max(0) as usize;
        for _ in 0..sel_save_cnt {
            sel_saves.push(read_envelope(rd, false)?);
        }
    }
    Ok(OriginalLocalSaveEnvelope {
        save_id,
        append_dir,
        append_name,
        title,
        message,
        full_message,
        local_stream,
        local_ex_stream,
        sel_saves,
    })
}

pub struct OriginalStreamWriter {
    data: Vec<u8>,
}

impl OriginalStreamWriter {
    pub fn new() -> Self {
        Self { data: Vec::new() }
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.data
    }

    pub fn push_i32(&mut self, v: i32) {
        push_i32(&mut self.data, v);
    }

    /// Packed native fields, not a Rust struct with unspecified layout or
    /// padding. One copy on little-endian hosts; retain portable LE encoding.
    pub fn push_i32s(&mut self, values: &[i32]) {
        #[cfg(target_endian = "little")]
        self.push_raw(bytemuck::cast_slice(values));
        #[cfg(target_endian = "big")]
        for &value in values {
            self.push_i32(value);
        }
    }

    pub fn push_i64(&mut self, v: i64) {
        push_i64(&mut self.data, v);
    }

    pub fn push_u32(&mut self, v: u32) {
        push_u32(&mut self.data, v);
    }

    pub fn push_u16(&mut self, v: u16) {
        push_u16(&mut self.data, v);
    }

    pub fn push_raw(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    pub fn position(&self) -> usize {
        self.data.len()
    }

    pub fn push_bool(&mut self, v: bool) {
        self.data.push(if v { 1 } else { 0 });
    }

    pub fn push_padding(&mut self, n: usize) {
        self.data.resize(self.data.len() + n, 0);
    }

    pub fn push_element(&mut self, codes: &[i32]) {
        let count = codes.len().min(31);
        for code in &codes[..count] {
            push_i32(&mut self.data, *code);
        }
        self.push_padding((31 - count) * 4);
        push_i32(&mut self.data, count as i32);
    }

    pub fn push_empty_element(&mut self) {
        self.push_padding(32 * 4);
    }

    pub fn push_empty_proc(&mut self) {
        self.push_i32(0);
        self.push_empty_element();
        self.push_i32(0);
        self.push_i32(0);
        self.push_bool(false);
        self.push_bool(false);
        self.push_bool(false);
        self.push_i32(0);
    }

    pub fn push_len_bytes(&mut self, bytes: &[u8]) {
        push_i32(&mut self.data, bytes.len() as i32);
        self.data.extend_from_slice(bytes);
    }

    pub fn push_str(&mut self, s: &str) {
        push_str_len(&mut self.data, s);
    }

    pub fn push_fixed_i32_list(&mut self, values: &[i64], fixed_len: usize) {
        let jump_pos = self.data.len();
        push_i32(&mut self.data, 0);
        push_i32(&mut self.data, fixed_len as i32);
        let count = values.len().min(fixed_len);
        for value in &values[..count] {
            push_i32(&mut self.data, *value as i32);
        }
        self.push_padding((fixed_len - count) * 4);
        let end = self.data.len() as i32;
        patch_i32(&mut self.data, jump_pos, end);
    }

    pub fn push_fixed_str_list(&mut self, values: &[String], fixed_len: usize) {
        let jump_pos = self.data.len();
        push_i32(&mut self.data, 0);
        push_i32(&mut self.data, fixed_len as i32);
        let count = values.len().min(fixed_len);
        for value in &values[..count] {
            push_str_len(&mut self.data, value);
        }
        // An absent string is exactly a four-byte zero UTF-16 length.
        self.push_padding((fixed_len - count) * 4);
        let end = self.data.len() as i32;
        patch_i32(&mut self.data, jump_pos, end);
    }

    pub fn push_extend_i32_list(&mut self, values: &[i64]) {
        push_i32(&mut self.data, values.len() as i32);
        for v in values {
            push_i32(&mut self.data, *v as i32);
        }
    }

    pub fn push_extend_str_list(&mut self, values: &[String]) {
        push_i32(&mut self.data, values.len() as i32);
        for v in values {
            push_str_len(&mut self.data, v);
        }
    }

    pub fn push_tid(&mut self, tid: &[u16; 7]) {
        for v in tid {
            push_u16(&mut self.data, *v);
        }
    }

    pub fn push_empty_fixed_array(&mut self) {
        let jump_pos = self.data.len();
        push_i32(&mut self.data, 0);
        push_i32(&mut self.data, 0);
        let end = self.data.len() as i32;
        patch_i32(&mut self.data, jump_pos, end);
    }

    pub fn push_fixed_items<T, F>(&mut self, values: &[T], mut write_one: F)
    where
        F: FnMut(&mut OriginalStreamWriter, &T),
    {
        let jump_pos = self.data.len();
        push_i32(&mut self.data, 0);
        push_i32(&mut self.data, values.len() as i32);
        for value in values {
            write_one(self, value);
        }
        let end = self.data.len() as i32;
        patch_i32(&mut self.data, jump_pos, end);
    }

    pub fn push_extend_items<T, F>(&mut self, values: &[T], mut write_one: F)
    where
        F: FnMut(&mut OriginalStreamWriter, &T),
    {
        push_i32(&mut self.data, values.len() as i32);
        for value in values {
            write_one(self, value);
        }
    }

    pub fn push_tid_zero(&mut self) {
        self.push_padding(14);
    }
}

/// Mutually exclusive native local-stream generations. File header sizes alone
/// do not identify these layouts; the VM probes record and array boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NativeLocalLayout {
    #[default]
    Current,
    Legacy,
    Early,
    Indexed,
    ShortElements,
}

impl NativeLocalLayout {
    pub(crate) fn is_indexed(self) -> bool {
        matches!(self, Self::Indexed | Self::ShortElements)
    }

    pub(crate) fn uses_early_records(self) -> bool {
        matches!(self, Self::Early | Self::Indexed | Self::ShortElements)
    }

    pub(crate) fn proc_trailer_bytes(self) -> usize {
        match self {
            Self::ShortElements => 6,
            _ => 7,
        }
    }

    pub(crate) fn indexed_settings_bytes(self) -> usize {
        match self {
            Self::ShortElements => 283,
            Self::Indexed => 303,
            _ => unreachable!("indexed settings require a split-file layout"),
        }
    }

    pub(crate) fn element_capacity(self) -> usize {
        match self {
            Self::ShortElements => 15,
            _ => 31,
        }
    }
}

#[derive(Clone)]
pub struct OriginalStreamReader<'a> {
    rd: Reader<'a>,
    /// Early Rust saves omitted GAN/orbit state and weather POD padding.
    /// Selected transactionally while reading a stage, never by file name.
    pub(crate) legacy_object_layout: bool,
    pub(crate) extended_native: bool,
    pub(crate) layout: NativeLocalLayout,
    inline_fixed_array_jumps: bool,
}

impl<'a> OriginalStreamReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            rd: Reader::new(data),
            legacy_object_layout: false,
            extended_native: false,
            layout: NativeLocalLayout::Current,
            inline_fixed_array_jumps: false,
        }
    }

    pub fn i32(&mut self) -> Result<i32> {
        self.rd.i32()
    }

    pub fn i64(&mut self) -> Result<i64> {
        self.rd.i64()
    }

    pub fn u16(&mut self) -> Result<u16> {
        self.rd.u16()
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(self.rd.i32()? as u32)
    }

    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.rd.u8()? != 0)
    }

    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.rd.take(n).map(|_| ())
    }

    pub fn element(&mut self) -> Result<Vec<i32>> {
        let cap = self.layout.element_capacity();
        let mut codes = [0i32; 31];
        for dst in &mut codes[..cap] {
            *dst = self.rd.i32()?;
        }
        let cnt = self.rd.i32()?.clamp(0, cap as i32) as usize;
        Ok(codes[..cnt].to_vec())
    }

    pub fn skip_element(&mut self) -> Result<()> {
        self.skip((self.layout.element_capacity() + 1) * 4)
    }

    pub fn skip_empty_proc(&mut self) -> Result<()> {
        let _ = self.i32()?;
        self.skip_element()?;
        let _ = self.i32()?;
        let _ = self.i32()?;
        let _ = self.bool()?;
        let _ = self.bool()?;
        let _ = self.bool()?;
        let _ = self.i32()?;
        Ok(())
    }

    pub fn tid(&mut self) -> Result<[u16; 7]> {
        let mut out = [0u16; 7];
        for v in &mut out {
            *v = self.rd.u16()?;
        }
        Ok(out)
    }

    pub fn take_raw(&mut self, n: usize) -> Result<&'a [u8]> {
        self.rd.take(n)
    }

    pub fn len_bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.rd.i32()?;
        if n < 0 {
            bail!("negative byte length {}", n);
        }
        Ok(self.rd.take(n as usize)?.to_vec())
    }

    pub fn remaining(&self) -> &'a [u8] {
        &self.rd.data[self.rd.pos..]
    }

    /// Current read offset inside the stream.
    pub fn position(&self) -> usize {
        self.rd.pos
    }

    /// Jump forward to an absolute offset inside the stream.
    pub fn seek(&mut self, pos: usize) -> Result<()> {
        if pos > self.rd.data.len() {
            bail!("seek out of bounds: want {}, stream {}", pos, self.rd.data.len());
        }
        if pos < self.rd.pos {
            bail!("seek backwards: want {}, at {}", pos, self.rd.pos);
        }
        self.rd.pos = pos;
        Ok(())
    }

    pub fn u8(&mut self) -> Result<u8> {
        self.rd.u8()
    }

    pub(crate) fn check_local_layout(&self, legacy: bool, pod_size: usize) -> Result<()> {
        let mut probe = self.clone();
        if !legacy {
            probe.string()?;
        }
        probe.skip(pod_size)?;
        for string_stack in [false, true, false] {
            let count = probe.i32()?;
            if count < 0 || count as usize > probe.remaining().len() / 4 {
                bail!("invalid local stack count {count}");
            }
            if string_stack {
                for _ in 0..count {
                    probe.string()?;
                }
            } else {
                probe.skip(count as usize * 4)?;
            }
        }
        probe.skip(12 + 76)?;
        if probe.layout != NativeLocalLayout::ShortElements {
            probe.string()?;
            probe.skip(44 + 8)?;
        }
        for _ in 0..if probe.layout == NativeLocalLayout::ShortElements {
            6
        } else {
            7
        } {
            let jump = probe.i32()?;
            let count = probe.i32()?;
            if count < 0 || count as usize > probe.remaining().len() / 4 {
                bail!("invalid local flag count {count}");
            }
            probe.skip(count as usize * 4)?;
            if jump < 0 || jump as usize != probe.rd.pos {
                bail!("invalid local flag boundary {jump}");
            }
        }
        Ok(())
    }

    pub(crate) fn count(&mut self, min_record_bytes: usize) -> Result<usize> {
        let pos = self.rd.pos;
        let count = self.i32()?;
        anyhow::ensure!(
            count >= 0 && count as usize <= self.remaining().len() / min_record_bytes,
            "invalid record count {count} at byte {pos}"
        );
        Ok(count as usize)
    }

    pub fn string(&mut self) -> Result<String> {
        self.rd.str_len()
    }

    /// Some native local saves store fixed-array values inline and use a zero
    /// boundary instead of an absolute end offset. The caller enables this
    /// only after recognizing the surrounding local-save stream.
    pub(crate) fn allow_inline_fixed_array_jumps(&mut self) {
        self.inline_fixed_array_jumps = true;
    }

    fn finish_fixed_array(&mut self, jump: i32) -> Result<()> {
        if jump == 0 && self.inline_fixed_array_jumps {
            return Ok(());
        }
        if jump < 0 {
            bail!("negative fixed-array jump {}", jump);
        }
        let jump = jump as usize;
        if jump > self.rd.data.len() {
            bail!(
                "fixed-array jump out of bounds: jump {}, stream {}",
                jump,
                self.rd.data.len()
            );
        }
        if self.rd.pos > jump {
            bail!(
                "fixed-array reader overran jump: pos {}, jump {}",
                self.rd.pos,
                jump
            );
        }
        self.rd.pos = jump;
        Ok(())
    }

    pub fn fixed_i32_list(&mut self) -> Result<Vec<i64>> {
        let jump = self.rd.i32()?;
        let cnt = self.rd.i32()?.max(0) as usize;
        let mut out = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            out.push(self.rd.i32()? as i64);
        }
        self.finish_fixed_array(jump)?;
        Ok(out)
    }

    pub fn fixed_str_list(&mut self) -> Result<Vec<String>> {
        let jump = self.rd.i32()?;
        let cnt = self.rd.i32()?.max(0) as usize;
        let mut out = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            out.push(self.rd.str_len()?);
        }
        self.finish_fixed_array(jump)?;
        Ok(out)
    }

    pub fn extend_i32_list(&mut self) -> Result<Vec<i64>> {
        let cnt = self.rd.i32()?.max(0) as usize;
        let mut out = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            out.push(self.rd.i32()? as i64);
        }
        Ok(out)
    }

    /// Probe a fixed-width array without consuming its absolute end offset.
    pub(crate) fn fixed_record_size(&self) -> Result<Option<usize>> {
        let mut probe = self.clone();
        let jump = probe.i32()?;
        let count = probe.count(1)?;
        let start = probe.rd.pos;
        probe.finish_fixed_array(jump)?;
        let bytes = probe.rd.pos - start;
        Ok(bytes
            .checked_div(count)
            .filter(|size| size * count == bytes))
    }

    pub fn fixed_items<T, F>(&mut self, mut read_one: F) -> Result<Vec<T>>
    where
        F: FnMut(&mut OriginalStreamReader<'a>) -> Result<T>,
    {
        let jump = self.rd.i32()?;
        let cnt = self.rd.i32()?.max(0) as usize;
        if cnt > self.remaining().len() {
            bail!("fixed item count exceeds stream");
        }
        let mut out = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            out.push(read_one(self)?);
        }
        self.finish_fixed_array(jump)?;
        Ok(out)
    }

    /// Known-layout structures must fill their array exactly. This also makes
    /// native/legacy probing unambiguous instead of silently skipping omissions.
    pub fn fixed_items_exact<T, F>(&mut self, mut read_one: F) -> Result<Vec<T>>
    where
        F: FnMut(&mut OriginalStreamReader<'a>) -> Result<T>,
    {
        let jump = self.i32()?;
        let cnt = self.i32()?;
        if cnt < 0
            || jump < 0
            || jump as usize > self.rd.data.len()
            || cnt as usize > self.remaining().len()
        {
            bail!("invalid fixed array header");
        }
        let mut out = Vec::with_capacity(cnt as usize);
        for _ in 0..cnt {
            out.push(read_one(self)?);
        }
        if self.rd.pos != jump as usize && !(jump == 0 && self.inline_fixed_array_jumps) {
            bail!(
                "fixed array layout mismatch: read through {}, expected {jump}",
                self.rd.pos
            );
        }
        Ok(out)
    }

    pub fn extend_items<T, F>(&mut self, mut read_one: F) -> Result<Vec<T>>
    where
        F: FnMut(&mut OriginalStreamReader<'a>) -> Result<T>,
    {
        let cnt = self.rd.i32()?.max(0) as usize;
        if cnt > self.remaining().len() {
            bail!("extended item count exceeds stream");
        }
        let mut out = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            out.push(read_one(self)?);
        }
        Ok(out)
    }

    pub fn skip_fixed_items<F>(&mut self, mut skip_one: F) -> Result<()>
    where
        F: FnMut(&mut OriginalStreamReader<'a>) -> Result<()>,
    {
        let jump = self.rd.i32()?;
        let cnt = self.rd.i32()?.max(0) as usize;
        for _ in 0..cnt {
            skip_one(self)?;
        }
        self.finish_fixed_array(jump)
    }
}

pub fn save_dir(project_dir: &Path) -> PathBuf {
    #[cfg(any(feature = "nfs", feature = "smb", feature = "host-storage"))]
    if let Ok(Some(root)) = game_network::fs::user_root(project_dir) {
        return root;
    }
    if let Some(dir) = crate::lang_variant::variant_save_dir(project_dir, "savedata") {
        return dir;
    }
    let default = project_dir.join("savedata");
    let localized = project_dir.join("savedata_zh");
    // The official Chinese release keeps its Windows saves here. Keep using
    // the previous Aether bank if the player has already made saves there.
    if localized.is_dir() && !has_numbered_save(&default) {
        return localized;
    }
    default
}

fn has_numbered_save(directory: &Path) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    entries.filter_map(|entry| entry.ok()).any(|entry| {
        let name = entry.file_name();
        let Some((number, extension)) = name.to_str().and_then(|name| name.split_once('.')) else {
            return false;
        };
        number.len() == 4
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && extension.eq_ignore_ascii_case("sav")
            && !entry.path().is_dir()
    })
}

pub fn original_save_no(
    save_cnt: usize,
    quick_save_cnt: usize,
    kind: SaveKind,
    idx: usize,
) -> usize {
    match kind {
        SaveKind::Normal => idx,
        SaveKind::Quick => save_cnt + idx,
        SaveKind::End => save_cnt + quick_save_cnt + idx,
    }
}

pub fn save_file_path_for_no(project_dir: &Path, save_no: usize) -> PathBuf {
    save_dir(project_dir).join(format!("{save_no:04}.sav"))
}

pub fn save_file_path_with_counts(
    project_dir: &Path,
    save_cnt: usize,
    quick_save_cnt: usize,
    kind: SaveKind,
    idx: usize,
) -> PathBuf {
    save_file_path_for_no(
        project_dir,
        original_save_no(save_cnt, quick_save_cnt, kind, idx),
    )
}

pub fn slot_save_no(project_dir: &Path, kind: SaveKind, idx: usize) -> usize {
    let save_cnt = configured_count(project_dir, false);
    let quick_save_cnt = configured_count(project_dir, true);
    original_save_no(save_cnt, quick_save_cnt, kind, idx)
}

pub fn save_file_path(project_dir: &Path, kind: SaveKind, idx: usize) -> PathBuf {
    save_file_path_for_no(project_dir, slot_save_no(project_dir, kind, idx))
}

pub fn thumb_candidate_paths_for_no(project_dir: &Path, save_no: usize) -> [PathBuf; 2] {
    let stem = format!("{save_no:04}");
    let dir = save_dir(project_dir);
    [
        dir.join(format!("{stem}.png")),
        dir.join(format!("{stem}.bmp")),
    ]
}

pub fn thumb_candidate_paths_with_counts(
    project_dir: &Path,
    save_cnt: usize,
    quick_save_cnt: usize,
    kind: SaveKind,
    idx: usize,
) -> [PathBuf; 2] {
    thumb_candidate_paths_for_no(
        project_dir,
        original_save_no(save_cnt, quick_save_cnt, kind, idx),
    )
}

pub fn read_header_from_path(path: &Path) -> Result<OriginalSaveHeader> {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        use std::io::Read;
        let resolved = crate::resource::resolve_game_file(path)?
            .ok_or_else(|| anyhow!("save file not found: {}", path.display()))?;
        let mut file = fs::File::open(&resolved)
            .with_context(|| format!("open save header {}", resolved.display()))?;
        // Menu queries only need the fixed header. Never read the compressed
        // scene, image state and continuation payload merely to find a date.
        let mut header = [0; SAVE_HEADER_SIZE];
        file.read_exact(&mut header)
            .with_context(|| format!("read save header {}", resolved.display()))?;
        OriginalSaveHeader::from_bytes(&header)
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let data = crate::resource::read_file_bytes(path)
            .with_context(|| format!("read save header {}", path.display()))?;
        OriginalSaveHeader::from_bytes(&data[..data.len().min(SAVE_HEADER_SIZE)])
    }
}

pub fn read_header(project_dir: &Path, kind: SaveKind, idx: usize) -> Option<OriginalSaveHeader> {
    let path = save_file_path(project_dir, kind, idx);
    read_header_from_path(&path).ok()
}

pub fn read_slot(project_dir: &Path, kind: SaveKind, idx: usize) -> Option<SaveSlotState> {
    read_header(project_dir, kind, idx).map(|h| h.to_slot())
}

pub fn read_slot_from_path(path: &Path) -> Option<SaveSlotState> {
    read_header_from_path(path).ok().map(|h| h.to_slot())
}

pub fn write_header_in_place(path: &Path, header: &OriginalSaveHeader) -> Result<()> {
    let mut data = crate::resource::read_file_bytes(path)
        .with_context(|| format!("read save file {}", path.display()))?;
    if data.len() < SAVE_HEADER_SIZE {
        bail!("save file too short for header update: {}", path.display());
    }
    data[..SAVE_HEADER_SIZE].copy_from_slice(&header.to_bytes());
    fs::write(path, data).with_context(|| format!("write save file {}", path.display()))?;
    crate::resource::invalidate_game_path_cache(path);
    Ok(())
}

pub fn write_local_save_file(
    path: &Path,
    slot: &SaveSlotState,
    env: &OriginalLocalSaveEnvelope,
) -> Result<()> {
    let payload = env.to_bytes();
    let packed = pack_buffer(&payload);
    let header = OriginalSaveHeader::from_slot(slot, packed.len());
    let mut out = header.to_bytes();
    out.extend_from_slice(&packed);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create save dir {}", parent.display()))?;
    }
    fs::write(path, out).with_context(|| format!("write save file {}", path.display()))?;
    crate::resource::invalidate_game_path_cache(path);
    Ok(())
}

pub fn write_slot_file(path: &Path, slot: &SaveSlotState) -> Result<()> {
    let env = OriginalLocalSaveEnvelope::empty_from_slot(slot);
    write_local_save_file(path, slot, &env)
}

pub fn read_local_save_file(
    path: &Path,
) -> Result<(OriginalSaveHeader, OriginalLocalSaveEnvelope)> {
    let data = crate::resource::read_file_bytes(path)
        .with_context(|| format!("read save file {}", path.display()))?;
    if data.len() < SAVE_HEADER_SIZE {
        bail!("save file too short: {}", path.display());
    }
    let header = OriginalSaveHeader::from_bytes(&data[..SAVE_HEADER_SIZE])?;
    let data_size = header.data_size.max(0) as usize;
    let end = SAVE_HEADER_SIZE
        .checked_add(data_size)
        .ok_or_else(|| anyhow!("save data size overflow"))?;
    if end > data.len() {
        bail!("save payload truncated: need {}, have {}", end, data.len());
    }
    let payload = unpack_buffer(&data[SAVE_HEADER_SIZE..end])?;
    let env = OriginalLocalSaveEnvelope::from_bytes(&payload)?;
    Ok((header, env))
}

pub fn write_global_save_file(project_dir: &Path, global_stream: &[u8]) -> Result<()> {
    let packed = pack_buffer(global_stream);
    let header = OriginalGlobalSaveHeader {
        major_version: 2,
        minor_version: 0,
        global_data_size: packed.len() as i32,
    };
    let path = save_dir(project_dir).join("global.sav");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create save dir {}", parent.display()))?;
    }
    let mut out = header.to_bytes();
    out.extend_from_slice(&packed);
    fs::write(&path, out).with_context(|| format!("write global save file {}", path.display()))?;
    crate::resource::invalidate_game_path_cache(&path);
    Ok(())
}

pub fn read_global_save_file(project_dir: &Path) -> Result<Vec<u8>> {
    let path = save_dir(project_dir).join("global.sav");
    let data = crate::resource::read_file_bytes(&path)
        .with_context(|| format!("read global save file {}", path.display()))?;
    if data.len() < GLOBAL_SAVE_HEADER_SIZE {
        bail!("global save file too short: {}", path.display());
    }
    let header = OriginalGlobalSaveHeader::from_bytes(&data[..GLOBAL_SAVE_HEADER_SIZE])?;
    // Siglus titles use the same global stream layout across the 1.2, 1.5,
    // and 2.0 revisions.  Seishoujo ships a native 1.5 global.sav, so reject
    // only versions whose stream layout is not understood by the loader.
    let supported = (header.major_version == 2 && header.minor_version == 0)
        || (header.major_version == 1 && matches!(header.minor_version, 2 | 5));
    if !supported {
        bail!(
            "unsupported global save version {}.{}",
            header.major_version,
            header.minor_version
        );
    }
    let size = header.global_data_size.max(0) as usize;
    let end = GLOBAL_SAVE_HEADER_SIZE
        .checked_add(size)
        .ok_or_else(|| anyhow!("global save data size overflow"))?;
    if end > data.len() {
        bail!(
            "global save payload truncated: need {}, have {}",
            end,
            data.len()
        );
    }
    unpack_buffer(&data[GLOBAL_SAVE_HEADER_SIZE..end])
}

/// Write the original per-scene read-flag file (`savedata/read.sav`).
///
/// C++ stores every scene row by scene name, followed by the exact byte count
/// and one byte per read flag.  Keeping the scene name is important because
/// scene indices can move when scripts are rebuilt.
pub fn write_read_save_file(project_dir: &Path, scene_rows: &[(String, Vec<u8>)]) -> Result<()> {
    let mut stream = OriginalStreamWriter::new();
    for (scene_name, flags) in scene_rows {
        stream.push_str(scene_name);
        stream.push_i32(flags.len().min(i32::MAX as usize) as i32);
        stream.push_raw(flags);
    }
    let packed = pack_buffer(&stream.into_inner());
    let path = save_dir(project_dir).join("read.sav");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create save dir {}", parent.display()))?;
    }
    let mut out = Vec::with_capacity(16 + packed.len());
    push_i32(&mut out, 1);
    push_i32(&mut out, 0);
    push_i32(&mut out, packed.len().min(i32::MAX as usize) as i32);
    push_i32(&mut out, scene_rows.len().min(i32::MAX as usize) as i32);
    out.extend_from_slice(&packed);
    fs::write(&path, out).with_context(|| format!("write read save file {}", path.display()))?;
    crate::resource::invalidate_game_path_cache(&path);
    Ok(())
}

/// Read `savedata/read.sav` without assigning rows to current scene indices.
/// The caller performs the original name lookup and exact flag-count check.
pub fn read_read_save_file(project_dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let path = save_dir(project_dir).join("read.sav");
    let data = crate::resource::read_file_bytes(&path)
        .with_context(|| format!("read read save file {}", path.display()))?;
    if data.len() < 16 {
        bail!("read save header too short: {}", data.len());
    }
    let mut header = Reader::new(&data[..16]);
    let major = header.i32()?;
    let minor = header.i32()?;
    let packed_size = header.i32()?;
    let scene_count = header.i32()?;
    if major != 1 || minor != 0 {
        bail!("unsupported read save version {}.{}", major, minor);
    }
    if packed_size < 0 || scene_count < 0 {
        bail!(
            "invalid read save header: packed_size={} scene_count={}",
            packed_size,
            scene_count
        );
    }
    let end = 16usize
        .checked_add(packed_size as usize)
        .ok_or_else(|| anyhow!("read save size overflow"))?;
    if end > data.len() {
        bail!(
            "read save payload truncated: need {}, have {}",
            end,
            data.len()
        );
    }
    let payload = unpack_buffer(&data[16..end])?;
    let mut rd = OriginalStreamReader::new(&payload);
    let mut rows = Vec::with_capacity(scene_count as usize);
    for _ in 0..scene_count as usize {
        let scene_name = rd.string()?;
        let count = rd.i32()?;
        if count < 0 {
            bail!(
                "negative read flag count {} for scene {}",
                count,
                scene_name
            );
        }
        let flags = rd.take_raw(count as usize)?.to_vec();
        rows.push((scene_name, flags));
    }
    Ok(rows)
}

pub fn write_config_save_file(
    project_dir: &Path,
    minor_version: i32,
    config_stream: &[u8],
) -> Result<()> {
    let packed = pack_buffer(config_stream);
    let header = OriginalConfigSaveHeader {
        major_version: 1,
        minor_version,
        config_data_size: packed.len() as i32,
    };
    let path = save_dir(project_dir).join("config.sav");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create save dir {}", parent.display()))?;
    }
    let mut out = header.to_bytes();
    out.extend_from_slice(&packed);
    fs::write(&path, out).with_context(|| format!("write config save file {}", path.display()))?;
    crate::resource::invalidate_game_path_cache(&path);
    Ok(())
}

pub fn read_config_save_file(project_dir: &Path) -> Result<(OriginalConfigSaveHeader, Vec<u8>)> {
    let path = save_dir(project_dir).join("config.sav");
    let data = crate::resource::read_file_bytes(&path)
        .with_context(|| format!("read config save file {}", path.display()))?;
    if data.len() < CONFIG_SAVE_HEADER_SIZE {
        bail!("config save file too short: {}", path.display());
    }
    let header = OriginalConfigSaveHeader::from_bytes(&data[..CONFIG_SAVE_HEADER_SIZE])?;
    if header.major_version != 1 || !matches!(header.minor_version, 1..=4) {
        bail!(
            "unsupported config save version {}.{}",
            header.major_version,
            header.minor_version
        );
    }
    let size = header.config_data_size.max(0) as usize;
    let end = CONFIG_SAVE_HEADER_SIZE
        .checked_add(size)
        .ok_or_else(|| anyhow!("config save data size overflow"))?;
    if end > data.len() {
        bail!(
            "config save payload truncated: need {}, have {}",
            end,
            data.len()
        );
    }
    let payload = unpack_buffer(&data[CONFIG_SAVE_HEADER_SIZE..end])?;
    Ok((header, payload))
}

pub fn pack_buffer(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + src.len() + (src.len() + 7) / 8);
    push_u32(&mut out, 0);
    push_u32(&mut out, src.len() as u32);
    for chunk in src.chunks(8) {
        let mut flag = 0u8;
        for i in 0..chunk.len() {
            flag |= 1u8 << i;
        }
        out.push(flag);
        out.extend_from_slice(chunk);
    }
    let arc_size = out.len() as u32;
    out[0..4].copy_from_slice(&arc_size.to_le_bytes());
    tpc_xor(&mut out);
    out
}

pub fn unpack_buffer(src: &[u8]) -> Result<Vec<u8>> {
    let mut data = src.to_vec();
    tpc_xor(&mut data);
    if data.len() < 8 {
        bail!("lzss payload too short");
    }
    let arc_size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    let org_size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if arc_size > data.len() {
        bail!("lzss arc_size out of bounds: {} > {}", arc_size, data.len());
    }
    let mut out = Vec::with_capacity(org_size);
    let mut p = 8usize;
    while out.len() < org_size {
        if p >= arc_size {
            bail!("lzss payload ended before output was complete");
        }
        let mut flags = data[p];
        p += 1;
        for _ in 0..8 {
            if out.len() >= org_size {
                break;
            }
            if flags & 1 != 0 {
                if p >= arc_size {
                    bail!("lzss literal out of bounds");
                }
                out.push(data[p]);
                p += 1;
            } else {
                if p + 2 > arc_size {
                    bail!("lzss backref out of bounds");
                }
                let token = u16::from_le_bytes([data[p], data[p + 1]]);
                p += 2;
                let offset = (token >> 4) as usize;
                let len = ((token & 0x0f) as usize) + 2;
                if offset == 0 || offset > out.len() {
                    bail!(
                        "lzss invalid backref offset {} at out {}",
                        offset,
                        out.len()
                    );
                }
                let base = out.len() - offset;
                for i in 0..len {
                    let b = out[base + i];
                    out.push(b);
                    if out.len() >= org_size {
                        break;
                    }
                }
            }
            flags >>= 1;
        }
    }
    Ok(out)
}

pub fn configured_count(project_dir: &Path, quick: bool) -> usize {
    let keys: [&str; 2] = if quick {
        ["#QUICK_SAVE.CNT", "QUICK_SAVE.CNT"]
    } else {
        ["#SAVE.CNT", "SAVE.CNT"]
    };
    configured_usize_any(project_dir, &keys, if quick { 3 } else { 10 }).min(10000)
}

pub fn configured_flag_count(project_dir: &Path) -> usize {
    configured_usize_any(project_dir, &["#FLAG.CNT", "FLAG.CNT"], 1000).min(10000)
}

pub fn configured_mwnd_waku_btn_count(project_dir: &Path) -> usize {
    configured_usize_any(project_dir, &["#WAKU.BTN.CNT", "WAKU.BTN.CNT"], 8).min(256)
}

fn configured_usize_any(_project_dir: &Path, _keys: &[&str], default_value: usize) -> usize {
    default_value
}

fn patch_i32(out: &mut [u8], off: usize, v: i32) {
    out[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_str_len(out: &mut Vec<u8>, s: &str) {
    if s.is_empty() {
        push_i32(out, 0);
        return;
    }
    let utf16: Vec<u16> = s.encode_utf16().collect();
    push_i32(out, utf16.len().min(i32::MAX as usize) as i32);
    for ch in utf16 {
        out.extend_from_slice(&ch.to_le_bytes());
    }
}

#[cfg(test)]
mod writer_fast_path_tests {
    use super::*;

    #[test]
    fn padded_elements_match_scalar_format_including_truncation() {
        for count in [0, 1, 12, 31, 32, 40] {
            let codes: Vec<_> = (0..count).map(|i| -1000 + i as i32).collect();
            let mut expected = vec![0xaa];
            for i in 0..31 {
                push_i32(&mut expected, codes.get(i).copied().unwrap_or(0));
            }
            push_i32(&mut expected, codes.len().min(31) as i32);
            let mut writer = OriginalStreamWriter::new();
            writer.push_raw(&[0xaa]);
            writer.push_element(&codes);
            assert_eq!(writer.into_inner(), expected);
        }
        let mut writer = OriginalStreamWriter::new();
        writer.push_empty_element();
        assert_eq!(writer.into_inner(), vec![0; 128]);
    }

    #[test]
    fn padded_lists_keep_absolute_jumps_integer_wrapping_and_utf16() {
        let ints = [i64::MIN, -1, 0, 1, i64::MAX];
        let strings: Vec<String> = ["", "ASCII", "中文", "𝄞", "e\u{301}"]
            .map(String::from)
            .into();
        for len in [0, 2, 5, 1000] {
            let mut writer = OriginalStreamWriter::new();
            writer.push_raw(&[0xaa, 0xbb, 0xcc]);
            writer.push_fixed_i32_list(&ints, len);
            writer.push_fixed_str_list(&strings, len);
            let mut expected = vec![0xaa, 0xbb, 0xcc];
            let jump = expected.len();
            push_i32(&mut expected, 0);
            push_i32(&mut expected, len as i32);
            for i in 0..len {
                push_i32(&mut expected, ints.get(i).copied().unwrap_or(0) as i32);
            }
            let end = expected.len() as i32;
            patch_i32(&mut expected, jump, end);
            let jump = expected.len();
            push_i32(&mut expected, 0);
            push_i32(&mut expected, len as i32);
            for i in 0..len {
                let units: Vec<_> = strings
                    .get(i)
                    .map(String::as_str)
                    .unwrap_or("")
                    .encode_utf16()
                    .collect();
                push_i32(&mut expected, units.len() as i32);
                for unit in units {
                    expected.extend_from_slice(&unit.to_le_bytes());
                }
            }
            let end = expected.len() as i32;
            patch_i32(&mut expected, jump, end);
            assert_eq!(writer.into_inner(), expected, "fixed length {len}");
        }
    }

    #[test]
    fn legacy_metadata_only_placeholders_are_not_loadable_slots() {
        let empty = SaveSlotState::default();
        let env = OriginalLocalSaveEnvelope::empty_from_slot(&empty);
        let packed = pack_buffer(&env.to_bytes());
        assert_eq!(packed.len() as i32, METADATA_ONLY_PLACEHOLDER_PACKED_SIZE);

        let placeholder = OriginalSaveHeader::from_slot(&empty, packed.len());
        assert!(!placeholder.to_slot().exist);

        let stamped = OriginalSaveHeader {
            year: 2026,
            month: 9,
            day: 16,
            ..placeholder
        };
        assert!(stamped.to_slot().exist);
    }

    #[test]
    fn zero_fixed_array_boundary_keeps_contiguous_values() {
        let bytes = [
            0, 0, 0, 0, // No jump table for this inline array.
            2, 0, 0, 0, // Two values.
            17, 0, 0, 0, 29, 0, 0, 0, 91, 0, 0, 0, // Following field.
        ];
        let mut unrelated = OriginalStreamReader::new(&bytes);
        assert!(unrelated.fixed_i32_list().is_err());

        let mut rd = OriginalStreamReader::new(&bytes);
        rd.allow_inline_fixed_array_jumps();
        assert_eq!(rd.fixed_i32_list().unwrap(), [17, 29]);
        assert_eq!(rd.i32().unwrap(), 91);

        let mut exact = OriginalStreamReader::new(&bytes);
        assert!(exact.fixed_items_exact(|rd| rd.i32()).is_err());
        let mut exact = OriginalStreamReader::new(&bytes);
        exact.allow_inline_fixed_array_jumps();
        assert_eq!(exact.fixed_items_exact(|rd| rd.i32()).unwrap(), [17, 29]);
        assert_eq!(exact.i32().unwrap(), 91);

        let mut wrong_boundary = bytes;
        wrong_boundary[0] = 20;
        let mut exact = OriginalStreamReader::new(&wrong_boundary);
        exact.allow_inline_fixed_array_jumps();
        assert!(exact.fixed_items_exact(|rd| rd.i32()).is_err());

        let mut malformed = OriginalStreamReader::new(&[
            24, 0, 0, 0, // Boundary past the stream.
            1, 0, 0, 0, 17, 0, 0, 0,
        ]);
        malformed.allow_inline_fixed_array_jumps();
        assert!(malformed.fixed_i32_list().is_err());
    }
}

fn push_utf16_fixed(out: &mut Vec<u8>, s: &str, units: usize) {
    let mut written = 0usize;
    for ch in s.encode_utf16().take(units.saturating_sub(1)) {
        out.extend_from_slice(&ch.to_le_bytes());
        written += 1;
    }
    while written < units {
        out.extend_from_slice(&0u16.to_le_bytes());
        written += 1;
    }
}

#[derive(Clone)]
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow!("reader overflow"))?;
        if end > self.data.len() {
            bail!(
                "reader out of bounds: need {}, have {}",
                end,
                self.data.len()
            );
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn i32(&mut self) -> Result<i32> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes(b.try_into().unwrap()))
    }

    fn u8(&mut self) -> Result<u8> {
        let b = self.take(1)?;
        Ok(b[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes(b.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes(b.try_into().unwrap()))
    }

    fn utf16_fixed(&mut self, units: usize) -> Result<String> {
        let bytes = self.take(units * 2)?;
        let mut u16s = Vec::new();
        for i in 0..units {
            let p = i * 2;
            let w = u16::from_le_bytes([bytes[p], bytes[p + 1]]);
            if w == 0 {
                break;
            }
            u16s.push(w);
        }
        Ok(String::from_utf16_lossy(&u16s))
    }

    fn str_len(&mut self) -> Result<String> {
        let len = self.i32()?;
        // `C_stream::push_str_len` writes -1 for a null TSTR, which the native
        // `pop_str_len` reads back as an empty string. Native saves use it for
        // strings the game never assigned (e.g. an unset font name).
        if len == -1 {
            return Ok(String::new());
        }
        if len < 0 {
            bail!("negative string length {} at offset {}", len, self.pos - 4);
        }
        let len = len as usize;
        let bytes = self.take(len * 2)?;
        let mut u16s = Vec::with_capacity(len);
        for i in 0..len {
            let p = i * 2;
            u16s.push(u16::from_le_bytes([bytes[p], bytes[p + 1]]));
        }
        Ok(String::from_utf16_lossy(&u16s))
    }
}

fn tpc_xor(data: &mut [u8]) {
    for (i, b) in data.iter_mut().enumerate() {
        *b ^= TPC_ANGOU_TABLE[i & 0xff];
    }
}

const TPC_ANGOU_TABLE: [u8; 256] = [
    0x8b, 0xe5, 0x5d, 0xc3, 0xa1, 0xe0, 0x30, 0x44, 0x00, 0x85, 0xc0, 0x74, 0x09, 0x5f, 0x5e, 0x33,
    0xc0, 0x5b, 0x8b, 0xe5, 0x5d, 0xc3, 0x8b, 0x45, 0x0c, 0x85, 0xc0, 0x75, 0x14, 0x8b, 0x55, 0xec,
    0x83, 0xc2, 0x20, 0x52, 0x6a, 0x00, 0xe8, 0xf5, 0x28, 0x01, 0x00, 0x83, 0xc4, 0x08, 0x89, 0x45,
    0x0c, 0x8b, 0x45, 0xe4, 0x6a, 0x00, 0x6a, 0x00, 0x50, 0x53, 0xff, 0x15, 0x34, 0xb1, 0x43, 0x00,
    0x8b, 0x45, 0x10, 0x85, 0xc0, 0x74, 0x05, 0x8b, 0x4d, 0xec, 0x89, 0x08, 0x8a, 0x45, 0xf0, 0x84,
    0xc0, 0x75, 0x78, 0xa1, 0xe0, 0x30, 0x44, 0x00, 0x8b, 0x7d, 0xe8, 0x8b, 0x75, 0x0c, 0x85, 0xc0,
    0x75, 0x44, 0x8b, 0x1d, 0xd0, 0xb0, 0x43, 0x00, 0x85, 0xff, 0x76, 0x37, 0x81, 0xff, 0x00, 0x00,
    0x04, 0x00, 0x6a, 0x00, 0x76, 0x43, 0x8b, 0x45, 0xf8, 0x8d, 0x55, 0xfc, 0x52, 0x68, 0x00, 0x00,
    0x04, 0x00, 0x56, 0x50, 0xff, 0x15, 0x2c, 0xb1, 0x43, 0x00, 0x6a, 0x05, 0xff, 0xd3, 0xa1, 0xe0,
    0x30, 0x44, 0x00, 0x81, 0xef, 0x00, 0x00, 0x04, 0x00, 0x81, 0xc6, 0x00, 0x00, 0x04, 0x00, 0x85,
    0xc0, 0x74, 0xc5, 0x8b, 0x5d, 0xf8, 0x53, 0xe8, 0xf4, 0xfb, 0xff, 0xff, 0x8b, 0x45, 0x0c, 0x83,
    0xc4, 0x04, 0x5f, 0x5e, 0x5b, 0x8b, 0xe5, 0x5d, 0xc3, 0x8b, 0x55, 0xf8, 0x8d, 0x4d, 0xfc, 0x51,
    0x57, 0x56, 0x52, 0xff, 0x15, 0x2c, 0xb1, 0x43, 0x00, 0xeb, 0xd8, 0x8b, 0x45, 0xe8, 0x83, 0xc0,
    0x20, 0x50, 0x6a, 0x00, 0xe8, 0x47, 0x28, 0x01, 0x00, 0x8b, 0x7d, 0xe8, 0x89, 0x45, 0xf4, 0x8b,
    0xf0, 0xa1, 0xe0, 0x30, 0x44, 0x00, 0x83, 0xc4, 0x08, 0x85, 0xc0, 0x75, 0x56, 0x8b, 0x1d, 0xd0,
    0xb0, 0x43, 0x00, 0x85, 0xff, 0x76, 0x49, 0x81, 0xff, 0x00, 0x00, 0x04, 0x00, 0x6a, 0x00, 0x76,
];
