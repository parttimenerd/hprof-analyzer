//! Raw synthetic-HPROF writer with caller-chosen object ids, record order,
//! duplicate records and class-loader ids. Complements `heap_builder.rs`
//! (which allocates ids itself and always uses loader 0). 8-byte ids only.
//!
//! Records are emitted in call order (class dumps first), so tests control
//! exactly where in the file each object lives relative to its referrers.

#![allow(dead_code)]

use std::collections::HashMap;

pub const T_OBJECT: u8 = 2;
pub const T_BOOL: u8 = 4;
pub const T_BYTE: u8 = 8;
pub const T_INT: u8 = 10;
pub const T_LONG: u8 = 11;
pub const T_CHAR: u8 = 5;

/// `java/lang/Object` (super 0, loader 0): present in every dump.
pub const OBJECT: u64 = 0x1000;

fn wid(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_be_bytes());
}

fn record(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut r = vec![tag];
    r.extend_from_slice(&0u32.to_be_bytes());
    r.extend_from_slice(&(body.len() as u32).to_be_bytes());
    r.extend_from_slice(body);
    r
}

pub fn id_bytes(v: u64) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

pub fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

pub struct RawDump {
    strings: Vec<u8>,
    str_ids: HashMap<String, u64>,
    next_str: u64,
    load: Vec<u8>,
    stacks: Vec<u8>,
    classes: Vec<u8>,
    heap: Vec<u8>,
    next_class_serial: u32,
    /// Extra trailing bytes appended to every LOAD_CLASS / STACK_FRAME /
    /// STACK_TRACE record body (future-format padding the parser must skip).
    pub pad: usize,
}

impl Default for RawDump {
    fn default() -> Self {
        Self::new()
    }
}

impl RawDump {
    pub fn new() -> Self {
        let mut d = RawDump {
            strings: Vec::new(),
            str_ids: HashMap::new(),
            next_str: 0x100,
            load: Vec::new(),
            stacks: Vec::new(),
            classes: Vec::new(),
            heap: Vec::new(),
            next_class_serial: 1,
            pad: 0,
        };
        d.class(OBJECT, "java/lang/Object", 0, 0, &[], &[]);
        d
    }

    fn name(&mut self, s: &str) -> u64 {
        if let Some(&id) = self.str_ids.get(s) {
            return id;
        }
        let id = self.next_str;
        self.next_str += 1;
        let mut body = Vec::new();
        wid(&mut body, id);
        body.extend_from_slice(s.as_bytes());
        self.strings.extend_from_slice(&record(0x01, &body));
        self.str_ids.insert(s.to_string(), id);
        id
    }

    /// Declare a class. `fields`: (name, hprof type code) instance fields;
    /// `statics`: (name, object id) Object-typed static fields.
    pub fn class(
        &mut self,
        id: u64,
        name: &str,
        super_id: u64,
        loader: u64,
        fields: &[(&str, u8)],
        statics: &[(&str, u64)],
    ) {
        let name_id = self.name(name);
        let mut lc = Vec::new();
        lc.extend_from_slice(&self.next_class_serial.to_be_bytes());
        wid(&mut lc, id);
        lc.extend_from_slice(&0u32.to_be_bytes());
        wid(&mut lc, name_id);
        lc.extend(std::iter::repeat_n(0xEEu8, self.pad));
        self.load.extend_from_slice(&record(0x02, &lc));
        let serial = self.next_class_serial;
        self.next_class_serial += 1;

        let mut b = vec![0x20u8];
        wid(&mut b, id);
        b.extend_from_slice(&serial.to_be_bytes());
        wid(&mut b, super_id);
        wid(&mut b, loader);
        for _ in 0..4 {
            wid(&mut b, 0); // signers, domain, res1, res2
        }
        b.extend_from_slice(&0u32.to_be_bytes()); // instance size
        b.extend_from_slice(&0u16.to_be_bytes()); // cp count
        b.extend_from_slice(&(statics.len() as u16).to_be_bytes());
        for &(n, v) in statics {
            let nid = self.name(n);
            wid(&mut b, nid);
            b.push(T_OBJECT);
            wid(&mut b, v);
        }
        b.extend_from_slice(&(fields.len() as u16).to_be_bytes());
        for &(n, t) in fields {
            let nid = self.name(n);
            wid(&mut b, nid);
            b.push(t);
        }
        self.classes.extend_from_slice(&b);
    }

    pub fn instance(&mut self, id: u64, class: u64, data: &[u8]) {
        let mut b = vec![0x21u8];
        wid(&mut b, id);
        b.extend_from_slice(&0u32.to_be_bytes());
        wid(&mut b, class);
        b.extend_from_slice(&(data.len() as u32).to_be_bytes());
        b.extend_from_slice(data);
        self.heap.extend_from_slice(&b);
    }

    pub fn obj_array(&mut self, id: u64, array_class: u64, elems: &[u64]) {
        let mut b = vec![0x22u8];
        wid(&mut b, id);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&(elems.len() as u32).to_be_bytes());
        wid(&mut b, array_class);
        for &e in elems {
            wid(&mut b, e);
        }
        self.heap.extend_from_slice(&b);
    }

    /// Primitive array; `count` is derived from `bytes` and the type code.
    pub fn prim_array(&mut self, id: u64, type_code: u8, bytes: &[u8]) {
        let elem = match type_code {
            4 | 8 => 1,
            5 | 9 => 2,
            6 | 10 => 4,
            7 | 11 => 8,
            _ => 1,
        };
        let mut b = vec![0x23u8];
        wid(&mut b, id);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&((bytes.len() / elem) as u32).to_be_bytes());
        b.push(type_code);
        b.extend_from_slice(bytes);
        self.heap.extend_from_slice(&b);
    }

    /// ROOT_THREAD_OBJ plus a one-frame STACK_TRACE for `thread_serial`, so the
    /// thread shows up in `report.threads`.
    pub fn thread_root(&mut self, obj: u64, thread_serial: u32) {
        let mut b = vec![0x08u8];
        wid(&mut b, obj);
        b.extend_from_slice(&thread_serial.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        self.heap.extend_from_slice(&b);

        let (m, sig, src) = (self.name("run"), self.name("()V"), self.name("T.java"));
        let frame_id = 0x9000 + thread_serial as u64;
        let mut f = Vec::new();
        wid(&mut f, frame_id);
        wid(&mut f, m);
        wid(&mut f, sig);
        wid(&mut f, src);
        f.extend_from_slice(&0u32.to_be_bytes());
        f.extend_from_slice(&1u32.to_be_bytes());
        f.extend(std::iter::repeat_n(0xEEu8, self.pad));
        self.stacks.extend_from_slice(&record(0x04, &f));
        let mut t = Vec::new();
        t.extend_from_slice(&(1000 + thread_serial).to_be_bytes());
        t.extend_from_slice(&thread_serial.to_be_bytes());
        t.extend_from_slice(&1u32.to_be_bytes());
        wid(&mut t, frame_id);
        t.extend(std::iter::repeat_n(0xEEu8, self.pad));
        self.stacks.extend_from_slice(&record(0x05, &t));
    }

    pub fn build(self) -> Vec<u8> {
        let mut out = b"JAVA PROFILE 1.0.2\0".to_vec();
        out.extend_from_slice(&8u32.to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&self.strings);
        out.extend_from_slice(&self.load);
        out.extend_from_slice(&self.stacks);
        let mut heap = self.classes;
        heap.extend_from_slice(&self.heap);
        out.extend_from_slice(&record(0x0C, &heap));
        out.extend_from_slice(&record(0x2C, &[]));
        out
    }
}

impl RawDump {
    /// Append an arbitrary, already-encoded heap-dump sub-record (e.g. a
    /// deliberately malformed CLASS_DUMP). Emitted in call order with the
    /// instances/arrays.
    pub fn raw_heap(&mut self, bytes: &[u8]) {
        self.heap.extend_from_slice(bytes);
    }

    /// Append an already-encoded sub-record to the class section (before all
    /// instance/array records).
    pub fn raw_class(&mut self, bytes: &[u8]) {
        self.classes.extend_from_slice(bytes);
    }
}
