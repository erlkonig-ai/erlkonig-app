"""Generate a small original plaintext page image for the ERP reader tests."""
from datetime import date
from pathlib import Path
import struct
import zlib

SIZE = 4096

# These are the physical column definitions of the two bootstrap tables.
TABLE_COLUMNS = [
    ("table_id",21),("dbspace_id",1),("count",23),("creator",21),
    ("table_page_count",2),("ext_page_count",2),("commit_action",2),
    ("share_type",2),("object_id",23),("last_modified_at",13),
    ("table_name",8),("table_type",19),("replicate",8),("server_type",19),
    ("tab_page_list",31,True),("ext_page_list",31,True),
    ("pct_free",21,True),("clustered_index_id",21,True),("encrypted",8),
    ("last_modified_tsn",23),("current_schema",21),
]
COLUMN_COLUMNS = [
    ("table_id",21),("column_id",21),("domain_id",1),("nulls",8),("width",21),
    ("scale",1),("object_id",23),("max_identity",20),("column_name",8),
    ("default",10,True),("user_type",1,True),("column_type",8),
    ("compressed",19),("collect_stats",19),("inline_max",1,True),
    ("inline_long",1,True),("lob_index",19,True),
    ("nonmaterialized_value",12,True),("start_schema",21),
]
USER_COLUMNS = [("book_date",6),("amount",27),("note",9,True),("bytes",28)]
WIDTHS = {1:2,2:4,6:4,8:128,9:80,10:32767,12:32767,13:8,19:1,20:8,21:4,23:8,27:8,28:32,31:32767}

def pack(fmt, *values):
    return struct.pack("<" + fmt, *values)

def string(data):
    if isinstance(data, str):
        data = data.encode("cp1252")
    assert len(data) < 128
    return bytes([len(data)]) + data

def page_list(*pages):
    return pack("III", 32, 1, sum(1 << n for n in pages))

def record(fields, flags=0):
    return pack("HB", len(fields)+3, flags) + fields

def table_row(table_id, name, count, pages, owner, encrypted="N"):
    return record(bytes([128 if pages else 0]) +
        pack("IHQIIIIIQQ", table_id,0,count,owner,len(pages),0,0,0,table_id,0) +
        string(name) + bytes([1]) + string("N") + bytes([1]) +
        (string(page_list(*pages)) if pages else b"") +
        string(encrypted) + pack("QI",0,0))

def column_row(table_id, position, spec):
    name, domain, *nullable = spec
    return record(bytes([0]) + pack("IIH",table_id,position,domain) +
        string("Y" if nullable else "N") + pack("IHQQ",WIDTHS[domain],2 if domain == 27 else 0,position,0) +
        string(name) + string("R") + bytes([0,1]) + pack("I",0))

def checksum(page):
    page[-4:] = pack("I",zlib.crc32(page[:-4]))
    return page

def stored(page, directory_end):
    # Reserve the raw footer for metadata, putting its displaced payload in the header.
    page[18:20] = page[-16:-14]
    page[6:16] = page[-14:-4]
    page[-16:-4] = pack("HHII",directory_end,1,1,0)
    return checksum(page)

def table_page(number, table_id, rows):
    page = bytearray(SIZE)
    page[:4] = pack("I",number)
    page[16:18] = bytes([4,3])
    page[22:28] = pack("HI",len(rows),table_id)
    end = SIZE-4
    for i, row in enumerate(rows):
        end -= len(row)
        assert end >= 28+2*len(rows)
        page[end:end+len(row)] = row
        page[28+2*i:30+2*i] = pack("H",end-28)
    return stored(page,len(rows))

def booking(year, numeric, note, blob, flags=0):
    minutes = (date(year,1,1)-date(1600,2,29)).days*1440
    return record(bytes([128 if note is not None else 0]) + pack("I",minutes) +
        numeric + (string(note) if note is not None else b"") + string(blob),flags)

def main():
    pages = [bytearray(SIZE) for _ in range(15)]
    header = pages[0]
    header[6] = 9
    header[16:32] = pack("IIHHI",3,0xda7aba5e,201,12,len(pages))
    header[0x19c:0x1a8] = b"windows-1252"
    checksum(header)
    columns = [column_row(t,i,s) for t,specs in ((1,TABLE_COLUMNS),(2,COLUMN_COLUMNS),(1000,USER_COLUMNS))
               for i,s in enumerate(specs,1)]
    pages[2] = table_page(2,1,[
        table_row(1,"ISYSTAB",4,[],0),table_row(2,"ISYSTABCOL",len(columns),[3],0),
        table_row(1000,"Bookings",2,[11,12],101),table_row(1001,"Protected",0,[],101,"Y")])
    pages[3] = table_page(3,2,columns)
    root = pages[10]
    root[:4] = pack("I",10)
    root[16] = 20
    stream = page_list(2)
    root[24:24+len(stream)] = stream
    stored(root,24+len(stream))
    # Decimal values are base 100, little-endian digits at exponent -1.
    pages[11] = table_page(11,1000,[booking(2022,bytes([2,63,34,12]),None,b"\x00\xff")])
    pages[12] = table_page(12,1000,[booking(2023,bytes([2,191,67,45]),"café",b""),
                                     booking(2000,bytes([1,192,1]),None,b"",flags=32)])
    # Valid-looking row on a page absent from the table's allocation list.
    pages[14] = table_page(14,1000,[booking(1999,bytes([1,192,1]),None,b"")])
    Path(__file__).with_name("plaintext.db").write_bytes(b"".join(pages))

if __name__ == "__main__":
    main()
