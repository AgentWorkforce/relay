//! Who listens on a loopback TCP port, read from the raw table
//! `GetExtendedTcpTable` returns (`listener_table`).
//!
//! The table is queried with OWNER_PID_LISTENER, so every returned row is a
//! listener. Do not re-filter dwState: Windows 11 can return zero or
//! unrelated states even in this listener-only table. Ownership and the
//! exact loopback endpoint still must match.

use std::mem::{offset_of, size_of};
use std::net::{Ipv4Addr, Ipv6Addr};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
};

const AF_INET: u16 = 2;
const AF_INET6: u16 = 23;

/// Where a table keeps its rows, and a row what is asked of it, in bytes.
struct Layout {
    rows: usize,
    row: usize,
    address: usize,
    port: usize,
    owner: usize,
}

const IPV4: Layout = Layout {
    rows: offset_of!(MIB_TCPTABLE_OWNER_PID, table),
    row: size_of::<MIB_TCPROW_OWNER_PID>(),
    address: offset_of!(MIB_TCPROW_OWNER_PID, dwLocalAddr),
    port: offset_of!(MIB_TCPROW_OWNER_PID, dwLocalPort),
    owner: offset_of!(MIB_TCPROW_OWNER_PID, dwOwningPid),
};

const IPV6: Layout = Layout {
    rows: offset_of!(MIB_TCP6TABLE_OWNER_PID, table),
    row: size_of::<MIB_TCP6ROW_OWNER_PID>(),
    address: offset_of!(MIB_TCP6ROW_OWNER_PID, ucLocalAddr),
    port: offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalPort),
    owner: offset_of!(MIB_TCP6ROW_OWNER_PID, dwOwningPid),
};

/// The processes listening on `host`:`port`, from one read of the table;
/// none for a host that is not a loopback address.
pub(super) fn owners(host: &str, port: u16) -> Vec<u32> {
    let (family, layout, loopback) = match host {
        "127.0.0.1" => (AF_INET, IPV4, Ipv4Addr::LOCALHOST.octets().to_vec()),
        "::1" => (AF_INET6, IPV6, Ipv6Addr::LOCALHOST.octets().to_vec()),
        _ => return Vec::new(),
    };
    super::listener_table(family)
        .and_then(|table| layout.owners(&table, &loopback, port))
        .unwrap_or_default()
}

impl Layout {
    /// The owners of the rows of `table` at `address`:`port`. The row count
    /// the table claims is bounded by the bytes there are.
    fn owners(&self, table: &[u64], address: &[u8], port: u16) -> Option<Vec<u32>> {
        let bytes: Vec<u8> = table.iter().flat_map(|word| word.to_ne_bytes()).collect();
        // Both tables start with dwNumEntries.
        let count = u32::from_ne_bytes(field(&bytes, 0)?);
        let owners = bytes
            .get(self.rows..)?
            .chunks_exact(self.row)
            .take(usize::try_from(count).ok()?)
            .filter(|row| {
                // The port is in network byte order in its field's first half.
                row.get(self.address..)
                    .is_some_and(|rest| rest.starts_with(address))
                    && field(row, self.port).map(u16::from_be_bytes) == Some(port)
            })
            .filter_map(|row| field(row, self.owner).map(u32::from_ne_bytes))
            .collect();
        Some(owners)
    }
}

/// The `N` bytes at `at`.
fn field<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}
