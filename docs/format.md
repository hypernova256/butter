# Object format

Status: draft, format version 1. This describes how butter encodes and
stores objects, so other implementations, such as a sync server, can read and
write them. `crates/butter-store` is the reference implementation.

## Object IDs

An object ID is the 32-byte BLAKE3 hash of:

```text
<kind name> 0x00 <body>
```

The kind names are `blob`, `tree`, `commit`, `view`, and `operation`.
Including the kind means two objects of different kinds never share an ID.

Object IDs are written as 64 lowercase hex digits. The all-zero ID names the
virtual root commit, which has no stored object.

## Change IDs

A change ID is 16 random bytes. It is written as 32 characters where each hex
digit `0` to `f` becomes a letter from `z` to `k`. For example, hex `0f`
becomes `zk`. The all-zero change ID belongs to the root commit.

## Encoding rules

- Lengths and counts are unsigned LEB128 varints, minimally encoded and at
  most 10 bytes.
- Other integers are big-endian and fixed width: `i16` is 2 bytes, `i64` is
  8 bytes.
- Byte strings are a varint length followed by the bytes. Strings are byte
  strings that must be valid UTF-8.
- IDs are their raw bytes with no length prefix.
- Every body starts with a format version byte, currently `1`.
- A body has exactly one valid encoding. Readers reject anything else,
  including trailing bytes.

## Bodies

A blob's body is the file's contents, or a symlink's target. It has no
version byte.

A **tree** body:

```text
version: u8 = 1
count: varint
count times:
  kind: u8      1 file, 2 executable file, 3 symlink, 4 tree
  name: bytes
  id: 32 bytes
```

Entries are sorted by name, compared as bytes, with no duplicates. A tree
entry may not point to the empty tree, since empty directories aren't
tracked. A name must
be 1 to 255 bytes, must not be `.` or `..`, must not contain `/` or NUL, and
must not match `.butter`, `.git`, or `.jj`. A name matches if it's equal
ignoring ASCII case after removing the code points HFS+ ignores: U+200C to
U+200F, U+202A to U+202E, U+206A to U+206F, and U+FEFF.

A **commit** body:

```text
version: u8 = 1
tree: 32 bytes
parent count: varint, at least 1
parents: 32 bytes each
change id: 16 bytes
author: signature
committer: signature
description: string
```

A commit whose only parent is the all-zero ID starts from the root commit.

A signature is:

```text
name: string
email: string
time: i64     milliseconds since the Unix epoch
tz offset: i16  minutes east of UTC
```

A **view** body records the repository state after an operation:

```text
version: u8 = 1
head count: varint
heads: 32-byte commit IDs, sorted, no duplicates
workspace count: varint
workspace count times, sorted by name:
  name: string
  working-copy commit: 32 bytes
  path: bytes     the workspace's directory; empty for the default workspace
  agent marker: u8  0 none, 1 followed by an agent
```

An agent is four strings: name, model, harness, and the harness's session
ID.

An **operation** body:

```text
version: u8 = 1
parent count: varint
parents: 32-byte operation IDs
view: 32 bytes
time: i64, tz offset: i16
user: string
host: string
workspace: string   the workspace the operation ran in
description: string
revert marker: u8   0 none,
                    1 an undo, followed by the 32-byte ID of the undone operation,
                    2 a redo, followed by the 32-byte ID of the undo it reverses
```

## Storage

An object is stored as a zstd frame that decompresses to one kind byte
followed by the body. The kind bytes are 1 blob, 2 tree, 3 commit, 4 view,
and 5 operation.

Objects live at `.butter/store/objects/<first two hex digits>/<other 62>`.
Readers check that the decompressed contents hash to the object's ID.

New objects are written to `.butter/store/tmp/`, made durable, and then
renamed into `objects/`, so a file in `objects/` is always complete.

## Timelines

Timelines aren't objects. Each change's timeline is a journal file,
`.butter/timelines/<change ID>`, so an event can be redacted by rewriting the
file and a timeline dropped by deleting it. The directory is mode 0700 and
each file 0600.

A journal is a sequence of records:

```text
length: u32, big-endian   the length of the event
checksum: 16 bytes        the start of the event's BLAKE3 hash
event: length bytes
```

Readers stop at the first record that's incomplete or whose checksum doesn't
match. An event is:

```text
version: u8 = 1
time: i64, tz offset: i16
actor: u8           1 a person, followed by name and email strings
                    2 an agent, followed by an agent
kind: u8, then:
  1 prompt          text: string
  2 reply           text: string
  3 tool call       tool: string, input: string (JSON)
  4 edit            before tree: 32 bytes, after tree: 32 bytes
  5 marker          label: string
  6 summary         text: string
```
