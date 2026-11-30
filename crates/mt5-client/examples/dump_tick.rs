//! Debug helper: print the raw bytes of a few tick records. Reads MT5_* env vars.
use mt5_client::Client;
#[tokio::main]
async fn main() -> mt5_client::Result<()> {
    let c = Client::connect_server(&std::env::var("MT5_SERVER").unwrap()).await?;
    c.login(std::env::var("MT5_LOGIN").unwrap().parse().unwrap(), &std::env::var("MT5_PASSWORD").unwrap()).await?;
    let s = c.subscribe_ticks(&["XAUUSDm"]).await?;
    println!("XAUUSDm id {} now {}", s[0].id, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let mut rx = c.raw_pushes();
    for _ in 0..3 {
        let f = rx.recv().await.unwrap();
        if f.cmd != 8 { continue; }
        for rec in f.payload.chunks(50) {
            let h: Vec<String> = rec.chunks(4).map(|w| w.iter().map(|b| format!("{b:02x}")).collect()).collect();
            println!("{}", h.join(" "));
            let u = |o: usize| u32::from_le_bytes(rec[o..o + 4].try_into().unwrap());
            println!("  u32@4={} u32@8={} i64@36={} u32@44={}", u(4), u(8), i64::from_le_bytes(rec[36..44].try_into().unwrap()), u(44));
        }
    }
    Ok(())
}
