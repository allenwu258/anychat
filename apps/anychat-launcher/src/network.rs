use std::{io, net::Ipv4Addr};

use crate::preferences::NetworkAdapter;

pub fn list_ipv4_adapters() -> io::Result<Vec<NetworkAdapter>> {
    let mut adapters = if_addrs::get_if_addrs()
        .map_err(io::Error::other)?
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(address)
                if !address.ip.is_unspecified() && !address.ip.is_loopback() =>
            {
                Some(NetworkAdapter {
                    id: interface.name,
                    ipv4: address.ip,
                })
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    adapters.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then_with(|| left.ipv4.octets().cmp(&right.ipv4.octets()))
    });
    adapters.dedup();
    Ok(adapters)
}

pub fn parse_ipv4(input: &str) -> Result<Ipv4Addr, String> {
    input
        .trim()
        .parse()
        .map_err(|_| format!("{input:?} is not a valid IPv4 address"))
}
