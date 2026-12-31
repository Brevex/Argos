use std::io::{self, Read, Seek};
use std::iter;
use std::ops::{ControlFlow, Range, RangeInclusive};
use std::sync::Arc;

use super::{ByteReader, SECTOR_BYTES, Scratch, jpeg};
use crate::finding::{ByteOffset, MediumError};

const MAX_COMPONENTS: usize = 4;

const MAX_TABLES: usize = 4;

const BLOCK_COEFFICIENTS: usize = 64;

const BLOCK_SAMPLES: u32 = 8;

const MAX_DC_CATEGORY: u8 = 15;

const MAX_CODE_BITS: usize = 16;

const SAMPLING_FACTORS: RangeInclusive<u16> = 1..=4;

const DC_SCALE: f32 = 8.0;

const DC_SLACK: i32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanStop {
    Complete,
    Broke,
    Short,
    Long,
    StoppedByCaller,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanOutcome {
    pub mcus_decoded: u32,
    pub mcus_required: u32,
    pub mcus_per_row: u32,
    pub mcu_height: u32,
    pub mcu_width: u32,
    pub width: u32,
    pub height: u32,
    pub end: ByteOffset,
    pub last_mcu_end: ByteOffset,
    pub stop: ScanStop,
    pub restart_interval: u16,
}

impl ScanOutcome {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.stop == ScanStop::Complete && self.mcus_decoded == self.mcus_required
    }

    fn without_mcus(end: u64, restart_interval: u16, stop: ScanStop) -> Self {
        Self {
            mcus_decoded: 0,
            mcus_required: 0,
            mcus_per_row: 0,
            mcu_height: 0,
            mcu_width: 0,
            width: 0,
            height: 0,
            end: ByteOffset::new(end),
            last_mcu_end: ByteOffset::new(end),
            stop,
            restart_interval,
        }
    }
}

pub fn scan<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<ScanOutcome, MediumError> {
    let payload = &mut scratch.payload;
    let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
    let segments = HeaderSegments::read(&mut bytes, payload)?;
    let restart_interval = segments.restart_interval;
    match segments.into_header(payload) {
        Ok(header) => {
            let first = DecoderPosition::default();
            let tolerate = AnomalyPolicy::Tolerate;
            decode_scan(&mut bytes, &header, first, tolerate, |_| {
                ControlFlow::Continue(())
            })
        }
        Err(stop) => {
            let end = bytes.position();
            Ok(ScanOutcome::without_mcus(end, restart_interval, stop))
        }
    }
}

#[derive(Debug)]
pub struct ScanSource<'a, R> {
    pub src: &'a mut R,
    pub header: &'a JpegHeader,
    pub limit: u64,
    pub scratch: &'a mut Scratch,
}

impl<R: Read + Seek> ScanSource<'_, R> {
    pub fn follow(
        self,
        from: DecoderPosition,
        sector_start: u64,
        each: impl FnMut(&DecodedMcu) -> ControlFlow<()>,
    ) -> Result<ScanOutcome, MediumError> {
        let mut bytes = ByteReader::new(self.src, 0, self.limit, &mut self.scratch.read_buffer);
        bytes.set_sector_start(sector_start);
        decode_scan(&mut bytes, self.header, from, AnomalyPolicy::Stop, each)
    }

    pub fn decode_from_unknown_offset(
        self,
        starts: Range<u64>,
        mut each: impl FnMut(WalkEvent, u64),
    ) -> Result<(), MediumError> {
        let buffer = &mut self.scratch.read_buffer;
        let mut bytes = ByteReader::new(self.src, starts.start, self.limit, buffer);
        let mut decoder = McuDecoder::new(
            &mut bytes,
            self.header,
            &DecoderPosition::default(),
            AnomalyPolicy::Tolerate,
        );
        while starts.contains(&decoder.reader.bytes.position()) {
            decoder.decode_stretch(&mut each)?;
            match decoder.reader.halt {
                Halt::None => {}
                Halt::Marker(jpeg::RST0..=jpeg::RST7) => decoder.reader.resume(),
                Halt::Marker(_) | Halt::Ended => decoder.reader.skip_to_next_sector(),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum WalkEvent {
    Entered,
    Mcu(DcSums, UnscaledTopRow),
    Restarted,
    Faulted,
    ImageEnded,
}

#[derive(Clone, Copy, Debug)]
pub struct DecodedMcu {
    pub dc_sums: DcSums,
    pub dc_ranges: DcRanges,
    pub edge_rows: EdgeRows,
    pub next: DecoderPosition,
}

pub type DcSums = [i32; MAX_COMPONENTS];

pub type DcRanges = [(i32, i32); LEVEL_COMPONENTS];

const EMPTY_DC_RANGES: DcRanges = [(i32::MAX, i32::MIN); LEVEL_COMPONENTS];

pub(super) type DcValues = [i32; MAX_COMPONENTS];

#[derive(Clone, Copy, Debug, Default)]
pub struct DecoderPosition {
    byte_offset: u64,
    bit_buffer: u64,
    buffered_bits: u32,
    dc_values: DcValues,
    mcu_index: u32,
    next_restart: u8,
}

impl DecoderPosition {
    #[must_use]
    pub fn byte_offset(&self) -> u64 {
        self.byte_offset
    }

    #[must_use]
    pub fn mcu_index(&self) -> u32 {
        self.mcu_index
    }

    pub(super) fn bit_offset(&self) -> u64 {
        self.byte_offset * 8 - u64::from(self.buffered_bits)
    }

    pub(super) fn buffered_bits(&self) -> u32 {
        self.buffered_bits
    }

    pub(super) fn dc_values(&self) -> DcValues {
        self.dc_values
    }

    pub(super) fn at_bit(
        data: &[u8],
        skipped: u8,
        mcu_index: u32,
        dc_values: DcValues,
        header: &JpegHeader,
    ) -> Option<Self> {
        let (byte_offset, bit_buffer) = match data {
            _ if skipped == 0 => (0, 0),
            [0xFF, 0x00, ..] => (2, 0xFF),
            [0xFF, ..] | [] => return None,
            [byte, ..] => (1, u64::from(*byte)),
        };
        let mcus_before = mcu_index.saturating_sub(1);
        let restarts = mcus_before.checked_div(u32::from(header.restart_interval));
        Some(Self {
            byte_offset,
            bit_buffer,
            buffered_bits: 8_u32.checked_sub(u32::from(skipped))? % 8,
            dc_values,
            mcu_index,
            next_restart: (restarts.unwrap_or(0) % 8) as u8,
        })
    }

    #[must_use]
    pub fn rebased(self, at: u64) -> Self {
        Self {
            byte_offset: at,
            ..self
        }
    }

    pub(super) fn byte_aligned(self) -> Self {
        Self {
            buffered_bits: 0,
            ..self
        }
    }
}

#[derive(Clone, Debug)]
pub struct JpegHeader {
    components: Vec<ScanComponent>,
    restart_interval: u16,
    width: u32,
    height: u32,
    mcu_width: u32,
    mcu_height: u32,
    mcus_per_row: u32,
    mcu_count: u32,
}

#[derive(Clone, Debug)]
struct ScanComponent {
    dc_table: Arc<HuffmanTable>,
    ac_table: Arc<HuffmanTable>,
    blocks_across: u16,
    blocks_down: u16,
    quantizers: VerticalQuantizers,
    row_weights: RowWeights,
    dc_limit: i32,
}

impl ScanComponent {
    fn blocks_per_mcu(&self) -> u16 {
        self.blocks_across * self.blocks_down
    }
}

impl JpegHeader {
    pub fn read<R: Read + Seek>(
        src: &mut R,
        start: ByteOffset,
        limit: u64,
        scratch: &mut Scratch,
    ) -> Result<Option<(Self, DecoderPosition)>, MediumError> {
        let payload = &mut scratch.payload;
        let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
        let segments = HeaderSegments::read(&mut bytes, payload)?;
        let first = DecoderPosition {
            byte_offset: bytes.position(),
            ..DecoderPosition::default()
        };
        let header = segments.into_header(payload).ok();
        Ok(header.map(|header| (header, first)))
    }

    #[must_use]
    pub fn without_limits(&self) -> Self {
        let mut header = Self {
            mcu_count: u32::MAX,
            ..self.clone()
        };
        for component in &mut header.components {
            component.dc_limit = i32::MAX;
        }
        header
    }

    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[must_use]
    pub fn mcu_size(&self) -> (u32, u32) {
        (self.mcu_width, self.mcu_height)
    }

    #[must_use]
    pub fn mcus_per_row(&self) -> u32 {
        self.mcus_per_row
    }

    #[must_use]
    pub fn mcu_count(&self) -> u32 {
        self.mcu_count
    }

    pub(super) fn restart_interval(&self) -> u16 {
        self.restart_interval
    }

    #[must_use]
    pub fn blocks_per_mcu(&self) -> [u16; LEVEL_COMPONENTS] {
        std::array::from_fn(|index| {
            let component = self.components.get(index);
            component.map_or(1, ScanComponent::blocks_per_mcu)
        })
    }

    #[must_use]
    pub fn level_per_dc_step(&self) -> Level {
        self.level_of(|component| f32::from(component.quantizers[0]) / DC_SCALE)
    }

    pub(super) fn dc_values_of_shift(&self, level_shift: Level) -> DcValues {
        let mut values = DcValues::default();
        let steps = level_shift.into_iter().zip(self.level_per_dc_step());
        for (value, (shift, step)) in values.iter_mut().zip(steps) {
            if step > 0.0 {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a few thousand steps at the most"
                )]
                let steps = (shift / step).round() as i32;
                *value = steps;
            }
        }
        values
    }

    #[must_use]
    pub fn vertical_scale(&self) -> Level {
        self.level_of(|component| f32::from(component.quantizers[1]))
    }

    fn level_of(&self, number: impl Fn(&ScanComponent) -> f32) -> Level {
        std::array::from_fn(|index| self.components.get(index).map_or(0.0, &number))
    }

    pub(super) fn level_of_dc_sums(&self) -> impl Fn(&DcSums) -> Level + use<> {
        let steps = self.level_per_dc_step();
        let blocks = self.blocks_per_mcu().map(f32::from);
        move |sums| {
            std::array::from_fn(|component| {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a level takes 15 bits, and of what is no level no digit counts"
                )]
                let sum = sums[component] as f32;
                sum / blocks[component] * steps[component] + MID_LEVEL
            })
        }
    }

    pub(super) fn dc_shift_range(&self, dc_ranges: &[DcRanges]) -> Option<(usize, DcRanges)> {
        if self.components.len() > LEVEL_COMPONENTS {
            return None;
        }
        let mut shifts: DcRanges = [(i32::MIN, i32::MAX); LEVEL_COMPONENTS];
        for (index, mcu) in dc_ranges.iter().enumerate().rev() {
            let mut narrowed = shifts;
            let own = self.components.iter().zip(mcu);
            for ((down, up), (component, (least, most))) in narrowed.iter_mut().zip(own) {
                *down = (*down).max((-component.dc_limit).saturating_sub(*least));
                *up = (*up).min(component.dc_limit.saturating_sub(*most));
            }
            if narrowed.iter().any(|(down, up)| down > up) {
                return Some((index + 1, shifts));
            }
            shifts = narrowed;
        }
        Some((0, shifts))
    }

    pub(super) fn dynamic_range_used(&self, dc_ranges: &[DcRanges]) -> f64 {
        self.components
            .iter()
            .take(LEVEL_COMPONENTS)
            .enumerate()
            .map(|(index, component)| {
                let widest = dc_ranges
                    .iter()
                    .map(|mcu| mcu[index])
                    .reduce(|all, own| (all.0.min(own.0), all.1.max(own.1)));
                let (least, most) = widest.unwrap_or_default();
                let [least, most, limit] = [least, most, component.dc_limit].map(f64::from);
                if self.restart_interval > 0 {
                    most.max(-least) / limit
                } else {
                    (most - least) / (2.0 * limit)
                }
            })
            .fold(0.0, f64::max)
    }

    pub(super) fn encode_flat_mcu(
        &self,
        values: &mut DcValues,
        goal: &DcValues,
        mut write: impl FnMut(u32, u32),
    ) -> Option<()> {
        const END_OF_BLOCK: u8 = 0x00;

        let values = values.iter_mut().zip(goal);
        for (component, (value, goal)) in self.components.iter().zip(values) {
            let dc = &component.dc_table;
            let (end, end_bits) = component.ac_table.code_of(END_OF_BLOCK)?;
            for _ in 0..component.blocks_per_mcu() {
                let (category, step) = dc.dc_step_towards(goal.wrapping_sub(*value))?;
                let (code, bits) = dc.code_of(category)?;
                write(code, bits);
                let raw = step.wrapping_sub(i32::from(step < 0)).cast_unsigned();
                write(raw & ((1 << category) - 1), u32::from(category));
                write(end, end_bits);
                *value = value.wrapping_add(step);
            }
        }
        Some(())
    }

    #[must_use]
    pub fn coding_key(&self) -> Box<[u8]> {
        self.coding_key_with(|across, down| [across, down])
    }

    #[must_use]
    pub(crate) fn coding_key_without_layout(&self) -> Box<[u8]> {
        self.coding_key_with(|across, down| [across * down, 1])
    }

    fn coding_key_with(&self, layout: impl Fn(u16, u16) -> [u16; 2]) -> Box<[u8]> {
        let mut coding = self.restart_interval.to_be_bytes().to_vec();
        for component in &self.components {
            let blocks = layout(component.blocks_across, component.blocks_down).map(u32::from);
            coding.extend(blocks.map(u32::to_be_bytes).as_flattened());
            component.dc_table.append_key(&mut coding);
            component.ac_table.append_key(&mut coding);
        }
        coding.into()
    }

    fn outcome(
        &self,
        stop: ScanStop,
        mcus_decoded: u32,
        last_mcu_end: u64,
        end: u64,
    ) -> ScanOutcome {
        ScanOutcome {
            mcus_decoded,
            mcus_required: self.mcu_count,
            mcus_per_row: self.mcus_per_row,
            mcu_height: self.mcu_height,
            mcu_width: self.mcu_width,
            width: self.width,
            height: self.height,
            end: ByteOffset::new(end),
            last_mcu_end: ByteOffset::new(last_mcu_end),
            stop,
            restart_interval: self.restart_interval,
        }
    }
}

const SYNC_START_BYTES: usize = 32;

const SYNC_WINDOW_BYTES: usize = 4096;

pub(super) fn synchronize(
    data: &[u8],
    header: &JpegHeader,
    scratch: &mut Scratch,
) -> Option<DecoderPosition> {
    let data = &data[..data.len().min(SYNC_WINDOW_BYTES)];
    let mut positions: Vec<DecoderPosition> = Vec::new();
    let mut first_shared = 0;
    for start in 0..data.len().min(SYNC_START_BYTES) {
        for skipped in 0..8 {
            let rest = &data[start..];
            let from = DecoderPosition::at_bit(rest, skipped, 0, DcValues::default(), header)?;
            let from = from.rebased(from.byte_offset + start as u64);
            let is_first = positions.is_empty();
            let shared = for_each_position(data, from, header, scratch, |position| {
                if is_first {
                    positions.push(position);
                    return ControlFlow::Continue(());
                }
                let bit = position.bit_offset();
                match positions.binary_search_by_key(&bit, DecoderPosition::bit_offset) {
                    Ok(index) => ControlFlow::Break(index),
                    Err(_) => ControlFlow::Continue(()),
                }
            });
            if !is_first {
                first_shared = first_shared.max(shared.break_value()?);
            }
        }
    }
    positions.get(first_shared).copied()
}

fn for_each_position<B>(
    data: &[u8],
    from: DecoderPosition,
    header: &JpegHeader,
    scratch: &mut Scratch,
    mut each: impl FnMut(DecoderPosition) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let mut src = io::Cursor::new(data);
    let limit = data.len() as u64;
    let buffer = &mut scratch.read_buffer;
    let mut bytes = ByteReader::new(&mut src, from.byte_offset, limit, buffer);
    let mut decoder = McuDecoder::new(&mut bytes, header, &from, AnomalyPolicy::Tolerate);
    while decoder.reader.halt == Halt::None {
        if decoder.decode_blocks(|_| {}).is_some() {
            decoder.reader.return_whole_bytes();
            each(DecoderPosition {
                dc_values: from.dc_values,
                ..decoder.position()
            })?;
        }
    }
    ControlFlow::Continue(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnomalyPolicy {
    Tolerate,
    Stop,
}

fn decode_scan<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    header: &JpegHeader,
    from: DecoderPosition,
    anomalies: AnomalyPolicy,
    mut each: impl FnMut(&DecodedMcu) -> ControlFlow<()>,
) -> Result<ScanOutcome, MediumError> {
    bytes.restart_blank_search();
    let mut decoder = McuDecoder::new(bytes, header, &from, anomalies);
    let (mut last, mut last_before_blank) = (None, None);
    let stop = loop {
        if decoder.mcu_index >= header.mcu_count() {
            break decoder.check_image_end(last)?;
        }
        if !decoder.pass_restart()? {
            break decoder.reader.stop_reason();
        }
        let Some(mcu) = decoder.next_measured()? else {
            break decoder.reader.stop_reason();
        };
        let is_past_blank = mcu.next.byte_offset > decoder.reader.bytes.first_blank_sector;
        if anomalies == AnomalyPolicy::Stop && (is_past_blank || decoder.reader.has_stray_fill) {
            break ScanStop::Broke;
        }
        last = Some(mcu.next);
        if !is_past_blank {
            last_before_blank = last;
        }
        if each(&mcu).is_break() {
            break ScanStop::StoppedByCaller;
        }
    };

    let McuDecoder { mut reader, .. } = decoder;
    reader.return_whole_bytes();
    let mut end = reader.bytes.position();
    if matches!(stop, ScanStop::Broke | ScanStop::Short | ScanStop::Long) {
        end = (end - reader.fill_bytes).min(reader.bytes.first_blank_sector);
        last = last_before_blank;
    }
    let (mcus_decoded, last_mcu_end) = last.map_or((from.mcu_index, end), |last| {
        (last.mcu_index, last.byte_offset)
    });
    Ok(header.outcome(stop, mcus_decoded, last_mcu_end, end))
}

struct McuDecoder<'a, 'b, R> {
    header: &'a JpegHeader,
    reader: BitReader<'a, 'b, R>,
    anomalies: AnomalyPolicy,
    dc_values: DcValues,
    mcu_index: u32,
    next_restart: u8,
}

impl<'a, 'b, R: Read + Seek> McuDecoder<'a, 'b, R> {
    fn new(
        bytes: &'a mut ByteReader<'b, R>,
        header: &'a JpegHeader,
        from: &DecoderPosition,
        anomalies: AnomalyPolicy,
    ) -> Self {
        Self {
            header,
            reader: BitReader::new(bytes, from),
            anomalies,
            dc_values: from.dc_values,
            mcu_index: from.mcu_index,
            next_restart: from.next_restart,
        }
    }

    fn position(&self) -> DecoderPosition {
        DecoderPosition {
            byte_offset: self.reader.bytes.position(),
            bit_buffer: self.reader.bit_buffer,
            buffered_bits: self.reader.buffered_bits,
            dc_values: self.dc_values,
            mcu_index: self.mcu_index,
            next_restart: self.next_restart,
        }
    }

    fn pass_restart(&mut self) -> Result<bool, MediumError> {
        let interval = u32::from(self.header.restart_interval);
        if self.mcu_index == 0 || !self.mcu_index.is_multiple_of(interval) {
            return Ok(true);
        }
        if self.reader.read_marker()? != Some(jpeg::RST0 + self.next_restart) {
            return Ok(false);
        }
        self.reader.resume();
        self.next_restart = (self.next_restart + 1) % 8;
        self.dc_values = DcValues::default();
        Ok(true)
    }

    fn next_measured(&mut self) -> Result<Option<DecodedMcu>, MediumError> {
        let mut dc_ranges = EMPTY_DC_RANGES;
        let mut edge_rows = EdgeRows::default();
        let dc_sums = match self.anomalies {
            AnomalyPolicy::Tolerate => self.next_mcu(|_| {}),
            AnomalyPolicy::Stop => self.next_mcu(|block| {
                if let Some((least, most)) = dc_ranges.get_mut(block.component_index) {
                    *least = (*least).min(block.coefficients[0]);
                    *most = (*most).max(block.coefficients[0]);
                }
                edge_rows.add(block);
            }),
        }?;
        Ok(dc_sums.map(|dc_sums| {
            self.mcu_index += 1;
            DecodedMcu {
                dc_sums,
                dc_ranges,
                edge_rows,
                next: self.position(),
            }
        }))
    }

    #[inline]
    fn next_mcu(&mut self, each: impl FnMut(&Block<'_>)) -> Result<Option<DcSums>, MediumError> {
        let dc_sums = self.decode_blocks(each);
        if dc_sums.is_some() {
            self.reader.return_whole_bytes();
        } else {
            self.reader.check_medium()?;
        }
        Ok(dc_sums)
    }

    #[inline]
    fn decode_blocks(&mut self, mut each: impl FnMut(&Block<'_>)) -> Option<DcSums> {
        let mut dc_sums: DcSums = [0; MAX_COMPONENTS];
        let values = self.dc_values.iter_mut().zip(&mut dc_sums);
        for (component_index, (component, (dc_value, dc_sum))) in
            self.header.components.iter().zip(values).enumerate()
        {
            for row in 0..component.blocks_down {
                for column in 0..component.blocks_across {
                    let mut coefficients = VerticalCoefficients::default();
                    let reader = &mut self.reader;
                    reader.read_block(component, dc_value, |coefficient, value| {
                        if let Some(vertical) = coefficients.get_mut(VERTICAL_INDEX[coefficient]) {
                            *vertical = value;
                        }
                    })?;
                    if self.anomalies == AnomalyPolicy::Stop
                        && dc_value.saturating_abs() > component.dc_limit
                    {
                        return None;
                    }
                    coefficients[0] = *dc_value;
                    *dc_sum = dc_sum.wrapping_add(*dc_value);
                    each(&Block {
                        component,
                        component_index,
                        column,
                        row,
                        coefficients,
                    });
                }
            }
        }
        Some(dc_sums)
    }

    fn check_image_end(&mut self, last: Option<DecoderPosition>) -> Result<ScanStop, MediumError> {
        if self.reader.read_marker()? == Some(jpeg::EOI) {
            return Ok(ScanStop::Complete);
        }
        let at = self.reader.bytes.position();
        let is_long = match last {
            Some(last) => self.has_more_mcus(&last)?,
            None => false,
        };
        self.reader.bytes.move_to(at);
        Ok(if is_long {
            ScanStop::Long
        } else {
            ScanStop::Broke
        })
    }

    fn has_more_mcus(&mut self, last: &DecoderPosition) -> Result<bool, MediumError> {
        const MOST: usize = 512;

        if last
            .mcu_index
            .is_multiple_of(u32::from(self.header.restart_interval))
        {
            return Ok(false);
        }
        self.reader.bytes.move_to(last.byte_offset);
        let mut decoder = McuDecoder::new(
            self.reader.bytes,
            self.header,
            last,
            AnomalyPolicy::Tolerate,
        );
        let mut end = None;
        for _ in 0..MOST {
            if decoder.next_mcu(|_| {})?.is_none() {
                break;
            }
            end = Some(decoder.reader.bytes.position());
        }
        Ok(end.is_some_and(|end| decoder.reader.marker_at(end) == Some(jpeg::EOI)))
    }

    fn decode_stretch(&mut self, each: &mut impl FnMut(WalkEvent, u64)) -> Result<(), MediumError> {
        let interval = u32::from(self.header.restart_interval);
        let mut at = self.reader.bytes.position();
        each(WalkEvent::Entered, at);
        self.dc_values = DcValues::default();
        let mut since_restart = 0;
        let mut next_restart = None;
        loop {
            let mut top_row = UnscaledTopRow::default();
            let dc_sums = self.next_mcu(|block| top_row.add(block))?;
            if let Some(dc_sums) = dc_sums.filter(|_| interval == 0 || since_restart < interval) {
                since_restart += 1;
                at = self.reader.bytes.position();
                each(WalkEvent::Mcu(dc_sums, top_row), at);
                continue;
            }
            match self.reader.marker_at(at) {
                Some(code @ jpeg::RST0..=jpeg::RST7)
                    if interval > 0
                        && next_restart
                            .is_none_or(|next| next == code && since_restart == interval) =>
                {
                    self.reader.resume();
                    at = self.reader.bytes.position();
                    if next_restart.is_none() {
                        each(WalkEvent::Restarted, at);
                    }
                    next_restart = Some(jpeg::RST0 + (code - jpeg::RST0 + 1) % 8);
                    since_restart = 0;
                    self.dc_values = DcValues::default();
                }
                Some(jpeg::EOI) if interval == 0 || next_restart.is_some() => {
                    each(WalkEvent::ImageEnded, at);
                    return Ok(());
                }
                _ => {
                    self.reader.return_whole_bytes();
                    each(WalkEvent::Faulted, self.reader.data_end());
                    return Ok(());
                }
            }
        }
    }
}

const FAST_FILL_BYTES: u32 = 7;

struct BitReader<'a, 'b, R> {
    bytes: &'a mut ByteReader<'b, R>,
    bit_buffer: u64,
    buffered_bits: u32,
    returnable_bytes: u32,
    halt: Halt,
    failure: Option<MediumError>,
    fill_bytes: u64,
    has_stray_fill: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Halt {
    #[default]
    None,
    Marker(u8),
    Ended,
}

impl<'a, 'b, R: Read + Seek> BitReader<'a, 'b, R> {
    fn new(bytes: &'a mut ByteReader<'b, R>, from: &DecoderPosition) -> Self {
        Self {
            bytes,
            bit_buffer: from.bit_buffer,
            buffered_bits: from.buffered_bits,
            returnable_bytes: 0,
            halt: Halt::None,
            failure: None,
            fill_bytes: 0,
            has_stray_fill: false,
        }
    }

    fn read_block(
        &mut self,
        component: &ScanComponent,
        dc_value: &mut i32,
        mut each: impl FnMut(usize, i32),
    ) -> Option<()> {
        let category = self.read_symbol(&component.dc_table)?;
        if category > MAX_DC_CATEGORY {
            return None;
        }
        if category > 0 {
            let difference = self.read_coefficient(category.into())?;
            *dc_value = dc_value.wrapping_add(difference);
        }
        let mut coefficient = 1;
        while coefficient < BLOCK_COEFFICIENTS {
            let symbol = self.read_symbol(&component.ac_table)?;
            match (symbol >> 4, symbol & 0x0F) {
                (15, 0) => coefficient += 16,
                (_, 0) => return Some(()),
                (run, size) => {
                    coefficient += usize::from(run);
                    if coefficient >= BLOCK_COEFFICIENTS {
                        return None;
                    }
                    each(coefficient, self.read_coefficient(size.into())?);
                    coefficient += 1;
                }
            }
        }
        (coefficient == BLOCK_COEFFICIENTS).then_some(())
    }

    #[inline]
    fn read_coefficient(&mut self, size: u32) -> Option<i32> {
        let bits = if self.buffered_bits >= size {
            self.buffered_bits -= size;
            ((self.bit_buffer >> self.buffered_bits) & 0xFFFF) as i32 & ((1 << size) - 1)
        } else {
            (0..size).try_fold(0, |bits, _| Some(bits << 1 | self.read_bit()?))?
        };
        Some(if bits < 1 << (size - 1) {
            bits - (1 << size) + 1
        } else {
            bits
        })
    }

    #[inline]
    fn read_symbol(&mut self, table: &HuffmanTable) -> Option<u8> {
        if self.buffered_bits >= LUT_BITS {
            let prefix = (self.bit_buffer >> (self.buffered_bits - LUT_BITS)) & LUT_MASK;
            let entry = table.lut[prefix as usize];
            if entry != LUT_MISS {
                let [length, symbol] = entry.to_be_bytes();
                self.buffered_bits -= u32::from(length);
                return Some(symbol);
            }
        }
        let mut code = 0;
        for length in 1..=MAX_CODE_BITS {
            code = code << 1 | self.read_bit()?;
            if code <= table.max_code[length] {
                let offset = usize::try_from(code - table.min_code[length]).ok()?;
                let symbols = &table.symbols[..table.symbol_count];
                return symbols
                    .get(table.first_symbol_index[length] + offset)
                    .copied();
            }
        }
        None
    }

    #[inline]
    fn read_bit(&mut self) -> Option<i32> {
        if self.buffered_bits == 0 {
            self.refill()?;
        }
        self.buffered_bits -= 1;
        Some(((self.bit_buffer >> self.buffered_bits) & 1) as i32)
    }

    #[inline]
    fn refill(&mut self) -> Option<()> {
        let unescaped = self.bytes.take_unescaped(FAST_FILL_BYTES as usize);
        (self.bit_buffer, self.buffered_bits, self.returnable_bytes) = match unescaped {
            Some(packed) => (packed, FAST_FILL_BYTES * 8, FAST_FILL_BYTES),
            None => (u64::from(self.next_data_byte()?), 8, 0),
        };
        Some(())
    }

    fn next_data_byte(&mut self) -> Option<u8> {
        self.read_data_byte().unwrap_or_else(|failure| {
            self.halt = Halt::Ended;
            self.failure = Some(failure);
            None
        })
    }

    fn read_data_byte(&mut self) -> Result<Option<u8>, MediumError> {
        match self.bytes.next()? {
            Some(0xFF) => {}
            Some(byte) => return Ok(Some(byte)),
            None => {
                self.halt = Halt::Ended;
                return Ok(None);
            }
        }
        let second = self.bytes.position();
        let code = jpeg::read_marker_code(self.bytes)?;
        if code == Some(0x00) {
            self.has_stray_fill |= self.bytes.position() > second + 1;
            return Ok(Some(0xFF));
        }
        self.halt_at(code, second);
        Ok(None)
    }

    #[inline(never)]
    fn halt_at(&mut self, code: Option<u8>, second: u64) {
        self.halt = code.map_or(Halt::Ended, Halt::Marker);
        self.fill_bytes = self.bytes.position().saturating_sub(second + 1);
    }

    fn check_medium(&mut self) -> Result<(), MediumError> {
        self.failure.take().map_or(Ok(()), Err)
    }

    #[inline]
    fn return_whole_bytes(&mut self) {
        let whole = (self.buffered_bits / 8).min(self.returnable_bytes);
        self.bytes.rewind(whole as usize);
        self.bit_buffer >>= whole * 8;
        self.buffered_bits -= whole * 8;
        self.returnable_bytes -= whole;
    }

    fn read_marker(&mut self) -> Result<Option<u8>, MediumError> {
        self.return_whole_bytes();
        self.buffered_bits = 0;
        let second = self.bytes.position() + 1;
        let code = jpeg::read_marker(self.bytes)?;
        self.halt_at(code, second);
        Ok(code)
    }

    fn marker_at(&self, at: u64) -> Option<u8> {
        match self.halt {
            Halt::Marker(code) if self.data_end() == at => Some(code),
            _ => None,
        }
    }

    fn data_end(&self) -> u64 {
        let marker_bytes = match self.halt {
            Halt::Marker(_) => self.fill_bytes + 2,
            Halt::None | Halt::Ended => 0,
        };
        self.bytes.position() - marker_bytes
    }

    fn stop_reason(&self) -> ScanStop {
        if self.halt == Halt::Marker(jpeg::EOI) {
            ScanStop::Short
        } else {
            ScanStop::Broke
        }
    }

    fn resume(&mut self) {
        self.halt = Halt::None;
        self.fill_bytes = 0;
    }

    fn skip_to_next_sector(&mut self) {
        let into_sector = self.bytes.position() % SECTOR_BYTES as u64;
        self.bytes.skip(SECTOR_BYTES as u64 - into_sector);
        self.resume();
    }
}

#[derive(Default)]
struct HeaderSegments {
    dc_tables: [Option<Arc<HuffmanTable>>; MAX_TABLES],
    ac_tables: [Option<Arc<HuffmanTable>>; MAX_TABLES],
    quantizers: [VerticalQuantizers; MAX_TABLES],
    frame: Option<Frame>,
    restart_interval: u16,
    has_unsupported_frame: bool,
    has_scan: bool,
}

impl HeaderSegments {
    fn read<R: Read + Seek>(
        bytes: &mut ByteReader<'_, R>,
        payload: &mut Vec<u8>,
    ) -> Result<Self, MediumError> {
        let mut segments = Self::default();
        let mut may_go_on = jpeg::read_soi(bytes)?;
        while may_go_on && let Some(code) = jpeg::read_marker(bytes)? {
            may_go_on = segments.read_segment(code, bytes, payload)?;
        }
        Ok(segments)
    }

    fn read_segment<R: Read + Seek>(
        &mut self,
        code: u8,
        bytes: &mut ByteReader<'_, R>,
        payload: &mut Vec<u8>,
    ) -> Result<bool, MediumError> {
        Ok(match code {
            jpeg::DHT => {
                jpeg::read_segment(bytes, payload)? && self.read_huffman_tables(payload).is_some()
            }
            jpeg::DQT => {
                let is_whole = jpeg::read_segment(bytes, payload)?;
                self.read_quantizers(payload);
                is_whole
            }
            jpeg::DRI => {
                let interval = jpeg::read_restart_interval(bytes)?;
                self.restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            jpeg::SOF0 | jpeg::SOF1 => {
                self.frame = if jpeg::read_segment(bytes, payload)? {
                    Frame::parse(code, payload)
                } else {
                    None
                };
                self.frame.is_some()
            }
            _ if jpeg::is_frame(code) => {
                self.has_unsupported_frame = true;
                jpeg::skip_segment(bytes)?
            }
            jpeg::SOS => {
                self.has_scan = jpeg::read_segment(bytes, payload)?;
                false
            }
            jpeg::DNL | jpeg::JPG | jpeg::DAC | 0xE0..=0xEF | jpeg::COM => {
                jpeg::skip_segment(bytes)?
            }
            _ => false,
        })
    }

    fn read_huffman_tables(&mut self, mut payload: &[u8]) -> Option<()> {
        while let Some((&selector, rest)) = payload.split_first() {
            let tables = match selector >> 4 {
                0 => &mut self.dc_tables,
                1 => &mut self.ac_tables,
                _ => return None,
            };
            let table = tables.get_mut(usize::from(selector & 0x0F))?;
            let (counts, rest) = rest.split_first_chunk()?;
            let symbols = counts.iter().copied().map(usize::from).sum();
            let (symbols, rest) = rest.split_at_checked(symbols)?;
            *table = Some(Arc::new(HuffmanTable::build(counts, symbols)?));
            payload = rest;
        }
        Some(())
    }

    fn read_quantizers(&mut self, mut payload: &[u8]) {
        while let Some((&selector, rest)) = payload.split_first() {
            let bytes = if selector >> 4 > 0 { 2 } else { 1 };
            let Some((values, rest)) = rest.split_at_checked(BLOCK_COEFFICIENTS * bytes) else {
                return;
            };
            if let Some(table) = self.quantizers.get_mut(usize::from(selector & 0x0F)) {
                *table = VERTICAL_COEFFICIENTS.map(|coefficient| {
                    let value = &values[coefficient * bytes..][..bytes];
                    value
                        .iter()
                        .fold(0, |sum, byte| sum << 8 | u16::from(*byte))
                });
            }
            payload = rest;
        }
    }

    fn into_header(self, sos: &[u8]) -> Result<JpegHeader, ScanStop> {
        if !self.has_scan {
            return Err(ScanStop::Broke);
        }
        if self.has_unsupported_frame {
            return Err(ScanStop::Unsupported);
        }
        let frame = self.frame.as_ref().ok_or(ScanStop::Broke)?;
        let selected = frame.select(sos).ok_or(ScanStop::Broke)?;
        if selected.len() < frame.components.len() {
            return Err(ScanStop::Unsupported);
        }
        let components: Option<_> = selected
            .iter()
            .map(|selected| self.scan_component(selected, frame))
            .collect();
        let [mcu_width, mcu_height] = frame.mcu_size();
        let mcus_per_row = frame.width.div_ceil(mcu_width);
        Ok(JpegHeader {
            components: components.ok_or(ScanStop::Unsupported)?,
            restart_interval: self.restart_interval,
            width: frame.width,
            height: frame.height,
            mcu_width,
            mcu_height,
            mcus_per_row,
            mcu_count: mcus_per_row * frame.height.div_ceil(mcu_height),
        })
    }

    fn scan_component(&self, selected: &SelectedComponent, frame: &Frame) -> Option<ScanComponent> {
        let component = selected.component;
        let quantizers = self.quantizers[component.quantizer];
        Some(ScanComponent {
            dc_table: Arc::clone(self.dc_tables[selected.dc_table].as_ref()?),
            ac_table: Arc::clone(self.ac_tables[selected.ac_table].as_ref()?),
            blocks_across: component.blocks_across,
            blocks_down: component.blocks_down,
            quantizers,
            row_weights: row_weights(quantizers.map(f32::from)),
            dc_limit: frame.dc_limit(i32::from(quantizers[0])),
        })
    }
}

#[derive(Debug)]
struct Frame {
    precision: u8,
    width: u32,
    height: u32,
    components: Vec<FrameComponent>,
}

#[derive(Clone, Copy, Debug)]
struct FrameComponent {
    id: u8,
    blocks_across: u16,
    blocks_down: u16,
    quantizer: usize,
}

struct SelectedComponent {
    component: FrameComponent,
    dc_table: usize,
    ac_table: usize,
}

impl Frame {
    fn parse(code: u8, payload: &[u8]) -> Option<Self> {
        let (&[precision, h0, h1, w0, w1, count], declared) = payload.split_first_chunk()?;
        if precision != 8 && (code != jpeg::SOF1 || precision != 12) {
            return None;
        }
        let [height, width] = [[h0, h1], [w0, w1]].map(|size| u32::from(u16::from_be_bytes(size)));
        let count = usize::from(count);
        if width == 0 || height == 0 || !(1..=MAX_COMPONENTS).contains(&count) {
            return None;
        }
        let components = declared
            .as_chunks()
            .0
            .get(..count)?
            .iter()
            .map(|&[id, sampling, quantizer]| {
                let factors = [sampling >> 4, sampling & 0x0F].map(u16::from);
                let are_valid = factors
                    .iter()
                    .all(|factor| SAMPLING_FACTORS.contains(factor));
                let [blocks_across, blocks_down] = if count == 1 { [1, 1] } else { factors };
                let quantizer = usize::from(quantizer);
                (are_valid && quantizer < MAX_TABLES).then_some(FrameComponent {
                    id,
                    blocks_across,
                    blocks_down,
                    quantizer,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            precision,
            width,
            height,
            components,
        })
    }

    fn mcu_size(&self) -> [u32; 2] {
        let factors = self.components.iter().fold([1, 1], |[across, down], own| {
            [across.max(own.blocks_across), down.max(own.blocks_down)]
        });
        factors.map(|blocks| BLOCK_SAMPLES * u32::from(blocks))
    }

    fn select(&self, payload: &[u8]) -> Option<Vec<SelectedComponent>> {
        let (&count, selected) = payload.split_first()?;
        let count = usize::from(count);
        if !(1..=self.components.len()).contains(&count) {
            return None;
        }
        selected
            .as_chunks()
            .0
            .get(..count)?
            .iter()
            .map(|&[id, tables]| {
                let [dc_table, ac_table] = [tables >> 4, tables & 0x0F].map(usize::from);
                let component = *self
                    .components
                    .iter()
                    .find(|component| component.id == id)?;
                (dc_table.max(ac_table) < MAX_TABLES).then_some(SelectedComponent {
                    component,
                    dc_table,
                    ac_table,
                })
            })
            .collect()
    }

    fn dc_limit(&self, quantizer: i32) -> i32 {
        let furthest = 8 << (self.precision - 1);
        if quantizer > 0 {
            (furthest + DC_SLACK + quantizer / 2) / quantizer
        } else {
            i32::MAX
        }
    }
}

const MAX_SYMBOLS: usize = 256;

const LUT_BITS: u32 = 10;

const LUT_SIZE: usize = 1 << LUT_BITS;

const LUT_MASK: u64 = (1 << LUT_BITS) - 1;

const LUT_MISS: u16 = 0;

#[derive(Clone, Debug)]
struct HuffmanTable {
    lut: [u16; LUT_SIZE],
    min_code: [i32; MAX_CODE_BITS + 1],
    max_code: [i32; MAX_CODE_BITS + 1],
    first_symbol_index: [usize; MAX_CODE_BITS + 1],
    symbols: [u8; MAX_SYMBOLS],
    symbol_count: usize,
}

impl HuffmanTable {
    fn build(counts: &[u8; MAX_CODE_BITS], symbols: &[u8]) -> Option<Self> {
        let mut table = Self {
            lut: [LUT_MISS; LUT_SIZE],
            min_code: [0; MAX_CODE_BITS + 1],
            max_code: [-1; MAX_CODE_BITS + 1],
            first_symbol_index: [0; MAX_CODE_BITS + 1],
            symbols: [0; MAX_SYMBOLS],
            symbol_count: symbols.len(),
        };
        table
            .symbols
            .get_mut(..symbols.len())?
            .copy_from_slice(symbols);
        let (mut code, mut index) = (0, 0);
        for (length, &count) in (1..).zip(counts) {
            if count > 0 {
                table.first_symbol_index[length] = index;
                table.min_code[length] = code;
                index += usize::from(count);
                code += i32::from(count);
                table.max_code[length] = code - 1;
                if code > 1 << length {
                    return None;
                }
            }
            code <<= 1;
        }
        table.fill_lut(counts);
        Some(table)
    }

    fn fill_lut(&mut self, counts: &[u8; MAX_CODE_BITS]) {
        let lengths = (1..)
            .zip(counts)
            .flat_map(|(length, &count)| iter::repeat_n(length, count.into()));
        let mut unfilled = self.lut.iter_mut();
        for (length, &symbol) in lengths.zip(&self.symbols[..self.symbol_count]) {
            let entry = u16::from_be_bytes([length, symbol]);
            unfilled
                .by_ref()
                .take(LUT_SIZE >> length)
                .for_each(|slot| *slot = entry);
        }
    }

    fn code_of(&self, symbol: u8) -> Option<(u32, u32)> {
        let index = self.symbols[..self.symbol_count]
            .iter()
            .position(|value| *value == symbol)?;
        (1..=MAX_CODE_BITS).find_map(|length| {
            let offset = index.checked_sub(self.first_symbol_index[length])?;
            let code = self.min_code[length] + i32::try_from(offset).ok()?;
            let bits = u32::try_from(length).ok()?;
            (code <= self.max_code[length]).then_some((code.cast_unsigned(), bits))
        })
    }

    fn dc_step_towards(&self, difference: i32) -> Option<(u8, i32)> {
        let has_code = |category: &u8| self.code_of(*category).is_some();
        let bits = i32::BITS - difference.unsigned_abs().leading_zeros();
        let category = u8::try_from(bits).unwrap_or(u8::MAX);
        if category <= MAX_DC_CATEGORY && has_code(&category) {
            return Some((category, difference));
        }
        let sign = if difference < 0 { -1 } else { 1 };
        if let Some(category) = (1..=MAX_DC_CATEGORY.min(category)).rev().find(has_code) {
            return Some((category, sign * ((1 << category) - 1)));
        }
        let category = (category..=MAX_DC_CATEGORY).find(has_code)?;
        Some((category, sign * (1 << (category - 1)) + difference))
    }

    fn append_key(&self, out: &mut Vec<u8>) {
        for (first, last) in self.min_code.iter().zip(&self.max_code).skip(1) {
            out.extend(u16::try_from(last - first + 1).unwrap_or(0).to_be_bytes());
        }
        out.extend(&self.symbols[..self.symbol_count]);
    }
}

pub const LEVEL_COMPONENTS: usize = 3;

pub type Level = [f32; LEVEL_COMPONENTS];

pub const MID_LEVEL: f32 = 128.0;

pub const ROW_HALVES: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowLevel {
    pub brightness: [f32; ROW_HALVES],
    pub color: [f32; LEVEL_COMPONENTS - 1],
}

impl Default for RowLevel {
    fn default() -> Self {
        Self {
            brightness: [MID_LEVEL; ROW_HALVES],
            color: [MID_LEVEL; LEVEL_COMPONENTS - 1],
        }
    }
}

impl RowLevel {
    #[must_use]
    pub fn level(&self) -> Level {
        let [left, right] = self.brightness;
        let [blue, red] = self.color;
        [left.midpoint(right), blue, red]
    }

    fn add(&mut self, block: &Block<'_>, offset: f32) {
        if block.component_index == 0 {
            block.add_to_halves(&mut self.brightness, offset);
        } else {
            block.add_to_color(&mut self.color, offset);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EdgeRows {
    pub top: RowLevel,
    pub bottom: RowLevel,
}

impl EdgeRows {
    fn add(&mut self, block: &Block<'_>) {
        let [top, bottom] = block.edge_offsets(&block.component.row_weights);
        if block.row == 0 {
            self.top.add(block, top);
        }
        if block.row + 1 == block.component.blocks_down {
            self.bottom.add(block, bottom);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UnscaledTopRow {
    pub dc: [f32; ROW_HALVES],
    pub above_dc: [f32; ROW_HALVES],
    pub color_above_dc: [f32; LEVEL_COMPONENTS - 1],
}

impl UnscaledTopRow {
    fn add(&mut self, block: &Block<'_>) {
        if block.row > 0 {
            return;
        }
        let [top, _] = block.edge_offsets(&TYPICAL_ROW_WEIGHTS[block.component_index.min(1)]);
        if block.component_index == 0 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a DC value of a picture takes 16 bits"
            )]
            block.add_to_halves(&mut self.dc, block.coefficients[0] as f32);
            block.add_to_halves(&mut self.above_dc, top);
        } else {
            block.add_to_color(&mut self.color_above_dc, top);
        }
    }
}

struct Block<'a> {
    component: &'a ScanComponent,
    component_index: usize,
    column: u16,
    row: u16,
    coefficients: VerticalCoefficients,
}

impl Block<'_> {
    fn edge_offsets(&self, weights: &RowWeights) -> [f32; 2] {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a coefficient of a picture takes 16 bits, and of what is no picture no digit \
                      counts"
        )]
        let added: RowWeights =
            std::array::from_fn(|index| self.coefficients[index] as f32 * weights[index]);
        let (even, odd) = added
            .as_chunks()
            .0
            .iter()
            .fold((0.0, 0.0), |(even, odd), [one, other]| {
                (even + one, odd + other)
            });
        [even + odd, even - odd]
    }

    fn add_to_halves(&self, halves: &mut [f32; ROW_HALVES], offset: f32) {
        let across = self.component.blocks_across;
        if across == 1 {
            *halves = halves.map(|half| half + offset);
        } else {
            let half = usize::from(self.column * 2 >= across);
            halves[half] += offset * 2.0 / f32::from(across);
        }
    }

    fn add_to_color(&self, color: &mut [f32; LEVEL_COMPONENTS - 1], offset: f32) {
        if let Some(color) = color.get_mut(self.component_index - 1) {
            *color += offset / f32::from(self.component.blocks_across);
        }
    }
}

const VERTICAL_COEFFICIENTS: [usize; 8] = [0, 2, 3, 9, 10, 20, 21, 35];

const VERTICAL_INDEX: [usize; BLOCK_COEFFICIENTS] = {
    let mut indices = [VERTICAL_COEFFICIENTS.len(); BLOCK_COEFFICIENTS];
    let mut index = 0;
    while index < VERTICAL_COEFFICIENTS.len() {
        indices[VERTICAL_COEFFICIENTS[index]] = index;
        index += 1;
    }
    indices
};

type VerticalCoefficients = [i32; VERTICAL_COEFFICIENTS.len()];

type VerticalQuantizers = [u16; VERTICAL_COEFFICIENTS.len()];

type RowWeights = [f32; VERTICAL_COEFFICIENTS.len()];

const ROW_WEIGHTS: RowWeights = [
    0.125, 0.173_380, 0.163_320, 0.146_984, 0.125, 0.098_211, 0.067_650, 0.034_488,
];

const TYPICAL_ROW_WEIGHTS: [RowWeights; 2] = [
    row_weights([0.0, 1.0, 1.167, 1.167, 1.5, 2.0, 4.083, 6.0]),
    row_weights([0.0, 1.0, 1.333, 2.611, 5.5, 5.5, 5.5, 5.5]),
];

const fn row_weights(mut quantizers: RowWeights) -> RowWeights {
    let mut index = 0;
    while index < quantizers.len() {
        quantizers[index] *= ROW_WEIGHTS[index];
        index += 1;
    }
    quantizers
}

#[cfg(test)]
mod tests {
    use super::{HuffmanTable, LUT_BITS, LUT_MISS, LUT_SIZE, MAX_CODE_BITS};

    fn canonical(table: &HuffmanTable, prefix: u16) -> Option<(u8, u32)> {
        let mut code = 0_i32;
        for length in 1..=LUT_BITS as usize {
            let bit = i32::from((prefix >> (LUT_BITS as usize - length)) & 1);
            code = (code << 1) | bit;
            if table.max_code[length] >= code {
                let offset = usize::try_from(code - table.min_code[length]).unwrap_or(usize::MAX);
                let symbol = table
                    .first_symbol_index
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < table.symbol_count)
                    .and_then(|at| table.symbols.get(at))
                    .copied()?;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "length is bounded by LUT_BITS"
                )]
                return Some((symbol, length as u32));
            }
        }
        None
    }

    fn tables() -> Vec<HuffmanTable> {
        let symbols: Vec<u8> = (0..=255).collect();
        let codes_of_length = |length: usize, codes: u8| {
            let mut counts = [0; MAX_CODE_BITS];
            counts[length - 1] = codes;
            counts
        };
        let tables: Vec<HuffmanTable> = (1..=MAX_CODE_BITS)
            .map(|length| {
                let codes = u8::try_from(1 << length.min(8)).unwrap_or(u8::MAX);
                (codes_of_length(length, codes), symbols.len())
            })
            .chain([
                ([1; MAX_CODE_BITS], symbols.len()),
                (codes_of_length(8, 200), 4),
            ])
            .filter_map(|(counts, len)| HuffmanTable::build(&counts, &symbols[..len]))
            .collect();
        assert!(tables.len() > 4, "the shapes must actually build");
        tables
    }

    #[test]
    fn any_dc_value_is_reached_with_the_codes_there_are() {
        for categories in [
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11][..],
            &[0, 3, 7],
            &[0, 11],
            &[0, 1],
        ] {
            let mut counts = [0; MAX_CODE_BITS];
            counts[3] = u8::try_from(categories.len()).expect("a few");
            let table = HuffmanTable::build(&counts, categories).expect("a table");
            for goal in [0_i32, 1, -1, 6, -7, 100, -1023, 1024, 2047] {
                let [mut value, mut steps] = [0; 2];
                while value != goal || steps == 0 {
                    let (category, step) = table.dc_step_towards(goal - value).expect("a way");
                    let (code, bits) = table.code_of(category).expect("one it has");
                    let prefix = u16::try_from(code << (LUT_BITS - bits)).expect("a prefix");
                    assert_eq!(canonical(&table, prefix), Some((category, bits)));
                    let bits = i32::BITS - step.unsigned_abs().leading_zeros();
                    assert_eq!(bits, u32::from(category), "{step} is of another category");
                    value += step;
                    steps += 1;
                    assert!(
                        steps <= goal.abs() + 1,
                        "{categories:?} never come to {goal}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_lookup_agrees_with_the_canonical_walk_on_every_prefix() {
        for table in tables() {
            for prefix in 0..LUT_SIZE {
                let byte = u16::try_from(prefix).expect("LUT_SIZE fits a u16");
                let entry = table.lut[prefix];
                match canonical(&table, byte) {
                    Some((symbol, length)) => assert_eq!(
                        entry,
                        (u16::try_from(length).expect("bounded by LUT_BITS") << 8)
                            | u16::from(symbol),
                        "prefix {byte:08b}: the walk decodes {symbol} in {length} bits and the \
                         table does not agree"
                    ),
                    None => assert_eq!(
                        entry, LUT_MISS,
                        "prefix {byte:08b}: the walk resolves nothing here, so the table must \
                         send it to the walk rather than answer for it"
                    ),
                }
            }
        }
    }
}
