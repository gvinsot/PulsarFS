mod cluster;
mod docker;
mod fs;
mod host;
mod journal;
mod lease;
mod locks;
mod mandate;
mod mount;
mod node;
mod pool;
mod rebuild;
mod replace;
mod rpc;
mod service;
mod standby;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    service::run(std::env::args_os().skip(1).collect())
}
