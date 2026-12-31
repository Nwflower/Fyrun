use run_vm::{End, Machine, device_tree, flat};
use std::{
    env, fs,
    io::{self, Write},
    time::Duration,
};

// Linux::place reads /dev/urandom, unavailable on Windows. Keep run-vm's own
// board description and add only the two /chosen properties for our archive.
fn word(b: &[u8], i: usize) -> usize {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize
}
fn set(b: &mut [u8], i: usize, n: usize) {
    b[i..i + 4].copy_from_slice(&(n as u32).to_be_bytes());
}
fn with_archive(mut tree: Vec<u8>, start: u64, end: u64) -> Result<Vec<u8>, String> {
    let (strings, sz, block) = (word(&tree, 12), word(&tree, 32), word(&tree, 36));
    let chosen = b"\0\0\0\x01chosen\0\0";
    let pos = tree
        .windows(chosen.len())
        .position(|b| b == chosen)
        .ok_or("no /chosen")?
        + chosen.len();
    if pos > strings || strings + sz > tree.len() {
        return Err("unsupported FDT layout".into());
    }
    tree.truncate(strings + sz);
    let mut props = Vec::new();
    for (name, addr) in [("linux,initrd-start", start), ("linux,initrd-end", end)] {
        for n in [3, 8, (tree.len() - strings) as u32] {
            props.extend(n.to_be_bytes());
        }
        props.extend(addr.to_be_bytes());
        tree.extend(name.as_bytes());
        tree.push(0);
    }
    let length = props.len();
    tree.splice(pos..pos, props);
    let total = tree.len();
    set(&mut tree, 4, total);
    set(&mut tree, 12, strings + length);
    set(&mut tree, 32, total - strings - length);
    set(&mut tree, 36, block + length);
    Ok(tree)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let argv: Vec<_> = env::args().collect();
    if argv.len() != 8 {
        return Err("monitor kernel initrd cmdline cores MiB timeout".into());
    }
    let mut vm = Machine::new(flat(&fs::read(&argv[1])?)?);
    vm.cpus = argv[5].parse()?;
    vm.ram.len = argv[6].parse::<u64>()? << 20;
    vm.heap = 288 << 20;
    vm.cache = 256 << 20;
    vm.limit = Duration::from_secs(argv[7].parse()?);
    let kernel = fs::read(&argv[2])?;
    let archive = fs::read(&argv[3])?;
    let base = vm.ram.at;
    let entry = base + (2 << 20);
    let start = base + (64 << 20);
    let end = start + archive.len() as u64;
    if kernel.get(56..60) != Some(b"ARM\x64")
        || kernel[8..16] != [0; 8]
        || entry + kernel.len() as u64 > start
        || end > base + vm.ram.len
    {
        return Err("expected pinned flat Alpine Image and matching RAM".into());
    }
    let tree = with_archive(device_tree(vm.cpus, vm.ram, &argv[4]), start, end)?;
    vm.load = vec![(base, tree), (entry, kernel), (start, archive)];
    vm.arm_entry = entry;
    vm.arm_x0 = base;
    let outcome = vm
        .listen(|line, _| {
            println!("{}", line.trim_end());
            let _ = io::stdout().flush();
        })
        .run()?;
    if !matches!(outcome.end, End::Off | End::Reset) {
        return Err(format!("{:?} {}", outcome.end, outcome.log).into());
    }
    Ok(())
}
