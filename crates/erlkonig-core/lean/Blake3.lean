/-!
# Pure Lean 4 BLAKE3 (Full Arbitrary-Length Specification)

Self-contained, zero-dependency, zero-FFI implementation of the BLAKE3
cryptographic hash function (standard 256-bit / 32-byte output) over
`ByteArray`, portable across Lean 4.15 and Lean 4.37.

Supports arbitrary input lengths (empty, single-block, multi-block chunk up to
1024 B, and multi-chunk Merkle tree > 1024 B) matching `blake3::hash` bit for
bit.
-/

namespace Blake3

private def IV : Array UInt32 := #[
  0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
  0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19
]

private def FLAG_CHUNK_START : UInt32 := 1
private def FLAG_CHUNK_END   : UInt32 := 2
private def FLAG_PARENT      : UInt32 := 4
private def FLAG_ROOT        : UInt32 := 8

private def BLOCK_LEN : Nat := 64
private def CHUNK_LEN : Nat := 1024

@[inline]
private def rotr32 (x : UInt32) (n : UInt32) : UInt32 :=
  (x >>> n) ||| (x <<< (32 - n))

@[inline]
private def g (s : Array UInt32) (a b c d : Nat) (mx my : UInt32) : Array UInt32 :=
  let sa := s[a]! + s[b]! + mx
  let sd := rotr32 (s[d]! ^^^ sa) 16
  let sc := s[c]! + sd
  let sb := rotr32 (s[b]! ^^^ sc) 12
  let sa := sa + sb + my
  let sd := rotr32 (sd ^^^ sa) 8
  let sc := sc + sd
  let sb := rotr32 (sb ^^^ sc) 7
  (((s.set! a sa).set! b sb).set! c sc).set! d sd

private def round (s : Array UInt32) (m : Array UInt32) : Array UInt32 :=
  -- Column step
  let s := g s 0 4  8 12 m[0]!  m[1]!
  let s := g s 1 5  9 13 m[2]!  m[3]!
  let s := g s 2 6 10 14 m[4]!  m[5]!
  let s := g s 3 7 11 15 m[6]!  m[7]!
  -- Diagonal step
  let s := g s 0 5 10 15 m[8]!  m[9]!
  let s := g s 1 6 11 12 m[10]! m[11]!
  let s := g s 2 7  8 13 m[12]! m[13]!
  let s := g s 3 4  9 14 m[14]! m[15]!
  s

private def permute (m : Array UInt32) : Array UInt32 :=
  #[ m[2]!,  m[6]!,  m[3]!,  m[10]!,
     m[7]!,  m[0]!,  m[4]!,  m[13]!,
     m[1]!,  m[11]!, m[12]!, m[5]!,
     m[9]!,  m[14]!, m[15]!, m[8]! ]

private def compress (cv : Array UInt32) (blockWords : Array UInt32)
    (counter : UInt64) (blockLen : UInt32) (flags : UInt32) : Array UInt32 := Id.run do
  let counterLo : UInt32 := counter.toUInt32
  let counterHi : UInt32 := (counter >>> 32).toUInt32
  let mut s : Array UInt32 := #[
    cv[0]!, cv[1]!, cv[2]!, cv[3]!, cv[4]!, cv[5]!, cv[6]!, cv[7]!,
    IV[0]!, IV[1]!, IV[2]!, IV[3]!, counterLo, counterHi, blockLen, flags
  ]
  let mut m := blockWords
  s := round s m; m := permute m
  s := round s m; m := permute m
  s := round s m; m := permute m
  s := round s m; m := permute m
  s := round s m; m := permute m
  s := round s m; m := permute m
  s := round s m
  for i in [:8] do
    let lo := s[i]! ^^^ s[i + 8]!
    let hi := s[i + 8]! ^^^ cv[i]!
    s := s.set! i lo
    s := s.set! (i + 8) hi
  return s

private def first8 (s : Array UInt32) : Array UInt32 :=
  #[s[0]!, s[1]!, s[2]!, s[3]!, s[4]!, s[5]!, s[6]!, s[7]!]

private def wordsFromBlockSlice (data : ByteArray) (offset : Nat) (len : Nat) : Array UInt32 := Id.run do
  let mut words : Array UInt32 := #[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
  for w in [:16] do
    let base := w * 4
    let b0 : UInt32 := if base     < len then (data.get! (offset + base)).toUInt32     else 0
    let b1 : UInt32 := if base + 1 < len then (data.get! (offset + base + 1)).toUInt32 else 0
    let b2 : UInt32 := if base + 2 < len then (data.get! (offset + base + 2)).toUInt32 else 0
    let b3 : UInt32 := if base + 3 < len then (data.get! (offset + base + 3)).toUInt32 else 0
    words := words.set! w (b0 ||| (b1 <<< 8) ||| (b2 <<< 16) ||| (b3 <<< 24))
  return words

private def wordsToBytes32 (words : Array UInt32) : ByteArray := Id.run do
  let mut out := ByteArray.empty
  for i in [:8] do
    let w := words[i]!
    out := out.push (w &&& 0xFF).toUInt8
    out := out.push ((w >>> 8) &&& 0xFF).toUInt8
    out := out.push ((w >>> 16) &&& 0xFF).toUInt8
    out := out.push ((w >>> 24) &&& 0xFF).toUInt8
  return out

private structure Output where
  inputCv : Array UInt32
  blockWords : Array UInt32
  counter : UInt64
  blockLen : UInt32
  flags : UInt32

private def Output.chainingValue (o : Output) : Array UInt32 :=
  first8 (compress o.inputCv o.blockWords o.counter o.blockLen o.flags)

private def Output.rootBytes32 (o : Output) : ByteArray :=
  let outWords := compress o.inputCv o.blockWords 0 o.blockLen (o.flags ||| FLAG_ROOT)
  wordsToBytes32 outWords

private def parentOutput (leftCv rightCv : Array UInt32) : Output :=
  let blockWords : Array UInt32 := #[
    leftCv[0]!,  leftCv[1]!,  leftCv[2]!,  leftCv[3]!,
    leftCv[4]!,  leftCv[5]!,  leftCv[6]!,  leftCv[7]!,
    rightCv[0]!, rightCv[1]!, rightCv[2]!, rightCv[3]!,
    rightCv[4]!, rightCv[5]!, rightCv[6]!, rightCv[7]!
  ]
  { inputCv := IV
  , blockWords := blockWords
  , counter := 0
  , blockLen := BLOCK_LEN.toUInt32
  , flags := FLAG_PARENT }

/-- Compress one chunk slice `data[chunkStart .. chunkStart + chunkLen)` into an `Output`.
    `chunkLen` must satisfy `chunkLen ≤ 1024`. Empty chunk (`chunkLen = 0`) is handled cleanly. -/
private def chunkOutput (data : ByteArray) (chunkStart : Nat) (chunkLen : Nat)
    (chunkCounter : UInt64) : Output := Id.run do
  let mut cv := IV
  let mut pos : Nat := 0
  let mut blocksCompressed : Nat := 0
  -- Compress all strictly preceding full 64-byte blocks inside this chunk.
  while pos + BLOCK_LEN < chunkLen do
    let blockWords := wordsFromBlockSlice data (chunkStart + pos) BLOCK_LEN
    let startFlag := if blocksCompressed == 0 then FLAG_CHUNK_START else 0
    cv := first8 (compress cv blockWords chunkCounter BLOCK_LEN.toUInt32 startFlag)
    pos := pos + BLOCK_LEN
    blocksCompressed := blocksCompressed + 1
  -- Final block of this chunk (may be 0..64 bytes).
  let rem := chunkLen - pos
  let finalWords := wordsFromBlockSlice data (chunkStart + pos) rem
  let startFlag := if blocksCompressed == 0 then FLAG_CHUNK_START else 0
  { inputCv := cv
  , blockWords := finalWords
  , counter := chunkCounter
  , blockLen := rem.toUInt32
  , flags := startFlag ||| FLAG_CHUNK_END }

/-- Compute the standard 32-byte BLAKE3 digest of `data` (arbitrary length). -/
def hash (data : ByteArray) : ByteArray := Id.run do
  let totalLen := data.size
  if totalLen <= CHUNK_LEN then
    return (chunkOutput data 0 totalLen 0).rootBytes32
  let mut cvStack : Array (Array UInt32) := #[]
  let mut offset : Nat := 0
  let mut chunkCounter : UInt64 := 0
  -- Process every full chunk that is followed by at least one more byte.
  while offset + CHUNK_LEN < totalLen do
    let mut newCv := (chunkOutput data offset CHUNK_LEN chunkCounter).chainingValue
    let mut totalChunks : UInt64 := chunkCounter + 1
    while (totalChunks &&& 1) == 0 do
      let leftCv := cvStack[cvStack.size - 1]!
      cvStack := cvStack.pop
      newCv := (parentOutput leftCv newCv).chainingValue
      totalChunks := totalChunks >>> 1
    cvStack := cvStack.push newCv
    offset := offset + CHUNK_LEN
    chunkCounter := chunkCounter + 1
  -- Final chunk (1..1024 bytes).
  let mut out := chunkOutput data offset (totalLen - offset) chunkCounter
  while !cvStack.isEmpty do
    let leftCv := cvStack[cvStack.size - 1]!
    cvStack := cvStack.pop
    out := parentOutput leftCv out.chainingValue
  return out.rootBytes32

/-- Compute the standard 32-byte BLAKE3 digest of a UTF-8 `String`. -/
def hashString (s : String) : ByteArray :=
  hash s.toUTF8

/-- Portable lowercase hexadecimal formatting (`String.ofList`-free for Lean 4.15 & 4.37). -/
def toHexLower (bytes : ByteArray) : String := Id.run do
  let digits : Array Char := #['0','1','2','3','4','5','6','7','8','9','a','b','c','d','e','f']
  let mut out := ""
  for i in [:bytes.size] do
    let b := (bytes.get! i).toNat
    out := out.push digits[b / 16]!
    out := out.push digits[b % 16]!
  return out

/-- Portable uppercase hexadecimal formatting (`String.ofList`-free for Lean 4.15 & 4.37). -/
def toHexUpper (bytes : ByteArray) : String := Id.run do
  let digits : Array Char := #['0','1','2','3','4','5','6','7','8','9','A','B','C','D','E','F']
  let mut out := ""
  for i in [:bytes.size] do
    let b := (bytes.get! i).toNat
    out := out.push digits[b / 16]!
    out := out.push digits[b % 16]!
  return out

end Blake3
