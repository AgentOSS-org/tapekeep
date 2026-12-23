use std::io::Write;

const PARQUET_MAGIC: &[u8; 4] = b"PAR1";

const CT_I32: u8 = 5;
const CT_I64: u8 = 6;
const CT_BINARY: u8 = 8;
const CT_LIST: u8 = 9;
const CT_STRUCT: u8 = 12;

const TYPE_INT64: i32 = 2;
const TYPE_BYTE_ARRAY: i32 = 6;
const CONVERTED_UTF8: i32 = 0;
const REP_REQUIRED: i32 = 0;
const CODEC_UNCOMPRESSED: i32 = 0;
const ENC_PLAIN: i32 = 0;
const PAGE_DATA: i32 = 0;

#[derive(Debug)]
pub enum ColumnData<'a> {
    Utf8 { name: &'a str, values: Vec<&'a str> },
    Int64 { name: &'a str, values: Vec<i64> },
}

pub fn write_parquet_table<W: Write>(
    writer: &mut W,
    columns: &[ColumnData<'_>],
) -> std::io::Result<usize> {
    let num_rows = columns
        .first()
        .map(|c| match c {
            ColumnData::Utf8 { values, .. } => values.len(),
            ColumnData::Int64 { values, .. } => values.len(),
        })
        .unwrap_or(0);

    let mut total_written = 0usize;
    writer.write_all(PARQUET_MAGIC)?;
    total_written += 4;

    struct ChunkMeta<'a> {
        name: &'a str,
        phys_type: i32,
        is_utf8: bool,
        file_offset: i64,
        total_size: i64,
        num_values: i64,
    }

    let mut metas = Vec::with_capacity(columns.len());
    for col in columns {
        let (name, phys_type, is_utf8, payload) = match col {
            ColumnData::Utf8 { name, values } => {
                let mut buf = Vec::new();
                for s in values {
                    let b = s.as_bytes();
                    let len = u32::try_from(b.len()).map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "parquet value exceeds u32 length",
                        )
                    })?;
                    buf.extend_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(b);
                }
                (*name, TYPE_BYTE_ARRAY, true, buf)
            }
            ColumnData::Int64 { name, values } => {
                let mut buf = Vec::with_capacity(values.len() * 8);
                for &v in values {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                (*name, TYPE_INT64, false, buf)
            }
        };

        let (chunk_offset, chunk_size) = if num_rows > 0 {
            let num_rows_i32 = i32::try_from(num_rows).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "parquet row count exceeds i32",
                )
            })?;
            let payload_len_i32 = i32::try_from(payload.len()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "parquet page exceeds i32 bytes",
                )
            })?;
            let page_header = encode_data_page_header(num_rows_i32, payload_len_i32);
            let offset = i64::try_from(total_written).unwrap_or(i64::MAX);
            writer.write_all(&page_header)?;
            writer.write_all(&payload)?;
            let size_usize = page_header.len() + payload.len();
            total_written += size_usize;
            (offset, i64::try_from(size_usize).unwrap_or(i64::MAX))
        } else {
            (0i64, 0i64)
        };

        metas.push(ChunkMeta {
            name,
            phys_type,
            is_utf8,
            file_offset: chunk_offset,
            total_size: chunk_size,
            num_values: num_rows as i64,
        });
    }

    let mut fmd = ThriftWriter::new();
    fmd.field_i32(1, 1);
    fmd.field_list_header(2, CT_STRUCT, 1 + metas.len());
    {
        let mut root_se = ThriftWriter::new();
        root_se.field_binary(4, b"tapekeep");
        root_se.field_i32(5, i32::try_from(metas.len()).unwrap_or(i32::MAX));
        root_se.stop();
        fmd.raw(&root_se.buf);
    }
    for m in &metas {
        let mut se = ThriftWriter::new();
        se.field_i32(1, m.phys_type);
        se.field_i32(3, REP_REQUIRED);
        se.field_binary(4, m.name.as_bytes());
        if m.is_utf8 {
            se.field_i32(6, CONVERTED_UTF8);
        }
        se.stop();
        fmd.raw(&se.buf);
    }
    fmd.field_i64(3, num_rows as i64);
    if num_rows == 0 {
        fmd.field_list_header(4, CT_STRUCT, 0);
    } else {
        fmd.field_list_header(4, CT_STRUCT, 1);
        {
            let mut rg = ThriftWriter::new();
            rg.field_list_header(1, CT_STRUCT, metas.len());
            let mut rg_bytes = 0i64;
            for m in &metas {
                rg_bytes += m.total_size;
                let mut cc = ThriftWriter::new();
                cc.field_i64(2, m.file_offset);
                cc.field_struct_header(3);
                {
                    let mut cm = ThriftWriter::new();
                    cm.field_i32(1, m.phys_type);
                    cm.field_list_header(2, CT_I32, 1);
                    cm.write_zigzag_i32(ENC_PLAIN);
                    cm.field_list_header(3, CT_BINARY, 1);
                    cm.write_binary(m.name.as_bytes());
                    cm.field_i32(4, CODEC_UNCOMPRESSED);
                    cm.field_i64(5, m.num_values);
                    cm.field_i64(6, m.total_size);
                    cm.field_i64(7, m.total_size);
                    cm.field_i64(9, m.file_offset);
                    cm.stop();
                    cc.raw(&cm.buf);
                }
                cc.stop();
                rg.raw(&cc.buf);
            }
            rg.field_i64(2, rg_bytes);
            rg.field_i64(3, num_rows as i64);
            rg.stop();
            fmd.raw(&rg.buf);
        }
    }
    fmd.field_binary(
        6,
        concat!("tapekeep-export ", env!("CARGO_PKG_VERSION")).as_bytes(),
    );
    fmd.stop();

    let fmd_len = u32::try_from(fmd.buf.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "parquet footer exceeds u32",
        )
    })?;
    writer.write_all(&fmd.buf)?;
    writer.write_all(&fmd_len.to_le_bytes())?;
    writer.write_all(PARQUET_MAGIC)?;
    total_written += fmd.buf.len() + 8;
    Ok(total_written)
}

fn encode_data_page_header(num_values: i32, byte_len: i32) -> Vec<u8> {
    let mut ph = ThriftWriter::new();
    ph.field_i32(1, PAGE_DATA);
    ph.field_i32(2, byte_len);
    ph.field_i32(3, byte_len);
    ph.field_struct_header(5);
    {
        let mut dph = ThriftWriter::new();
        dph.field_i32(1, num_values);
        dph.field_i32(2, ENC_PLAIN);
        dph.field_i32(3, ENC_PLAIN);
        dph.field_i32(4, ENC_PLAIN);
        dph.stop();
        ph.raw(&dph.buf);
    }
    ph.stop();
    ph.buf
}

struct ThriftWriter {
    buf: Vec<u8>,
    last_field_id: i16,
}

impl ThriftWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            last_field_id: 0,
        }
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn write_field_header(&mut self, field_id: i16, compact_type: u8) {
        let delta = field_id - self.last_field_id;
        if (1..=15).contains(&delta)
            && let Ok(delta_u8) = u8::try_from(delta)
        {
            self.buf.push((delta_u8 << 4) | (compact_type & 0x0F));
        } else {
            self.buf.push(compact_type & 0x0F);
            self.write_zigzag_i32(i32::from(field_id));
        }
        self.last_field_id = field_id;
    }

    fn field_i32(&mut self, field_id: i16, val: i32) {
        self.write_field_header(field_id, CT_I32);
        self.write_zigzag_i32(val);
    }

    fn field_i64(&mut self, field_id: i16, val: i64) {
        self.write_field_header(field_id, CT_I64);
        self.write_zigzag_i64(val);
    }

    fn field_binary(&mut self, field_id: i16, bytes: &[u8]) {
        self.write_field_header(field_id, CT_BINARY);
        self.write_binary(bytes);
    }

    fn field_struct_header(&mut self, field_id: i16) {
        self.write_field_header(field_id, CT_STRUCT);
    }

    fn field_list_header(&mut self, field_id: i16, elem_type: u8, len: usize) {
        self.write_field_header(field_id, CT_LIST);
        if len < 15
            && let Ok(len_u8) = u8::try_from(len)
        {
            self.buf.push((len_u8 << 4) | (elem_type & 0x0F));
        } else {
            self.buf.push(0xF0 | (elem_type & 0x0F));
            self.write_varint_u64(len as u64);
        }
    }

    fn write_binary(&mut self, bytes: &[u8]) {
        self.write_varint_u64(bytes.len() as u64);
        self.buf.extend_from_slice(bytes);
    }

    fn write_zigzag_i32(&mut self, v: i32) {
        let zz = ((v << 1) ^ (v >> 31)).cast_unsigned();
        self.write_varint_u64(u64::from(zz));
    }

    fn write_zigzag_i64(&mut self, v: i64) {
        let zz = ((v << 1) ^ (v >> 63)).cast_unsigned();
        self.write_varint_u64(zz);
    }

    fn write_varint_u64(&mut self, mut n: u64) {
        while n >= 0x80 {
            let low = u8::try_from(n & 0x7F).unwrap_or(0);
            self.buf.push(low | 0x80);
            n >>= 7;
        }
        self.buf.push(u8::try_from(n).unwrap_or(0));
    }

    fn stop(&mut self) {
        self.buf.push(0);
    }
}
