use hickory_resolver::proto::op::{Message, OpCode, ResponseCode};
use hickory_resolver::proto::rr::rdata::NAPTR;
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use peppol::sbdh::Id;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
pub const ZONE: &str = "sml.test";

/// BDXL name -> NAPTR target URL; "servfail" makes the server fail for that name, "hang" never answers.
pub type Zone = Arc<Mutex<HashMap<String, String>>>;

pub fn bdxl(value: &str) -> String {
    peppol::smp::bdxl_name(&Id::participant(value), ZONE).to_ascii_lowercase()
}

/// A UDP DNS server answering NAPTR queries for the names in `zone`.
pub async fn dns(zone: Zone) -> SocketAddr {
    dns_at(zone, "127.0.0.1:0").await
}

pub async fn dns_at(zone: Zone, addr: &str) -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind(addr).await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else { return };
            let Ok(q) = Message::from_vec(&buf[..n]) else { continue };
            let mut r = Message::response(q.metadata.id, OpCode::Query);
            let mut code = ResponseCode::NXDomain;
            for query in &q.queries {
                r.add_query(query.clone());
                let name = query.name().to_ascii().trim_end_matches('.').to_ascii_lowercase();
                let target = zone.lock().unwrap().get(&name).cloned();
                match target {
                    Some(t) if t == "hang" => code = ResponseCode::Unknown(u16::MAX),
                    Some(t) if t == "servfail" => code = ResponseCode::ServFail,
                    Some(url) if query.query_type() == RecordType::NAPTR => {
                        let naptr = NAPTR::new(
                            100,
                            10,
                            b"U".to_vec().into(),
                            b"Meta:SMP".to_vec().into(),
                            format!("!^.*$!{url}!").into_bytes().into(),
                            Name::root(),
                        );
                        r.add_answer(Record::from_rdata(query.name().clone(), 60, RData::NAPTR(naptr)));
                        code = ResponseCode::NoError;
                    }
                    _ => {}
                }
            }
            if code == ResponseCode::Unknown(u16::MAX) {
                continue;
            }
            r.metadata.response_code = code;
            let _ = sock.send_to(&r.to_vec().unwrap(), from).await;
        }
    });
    addr
}
