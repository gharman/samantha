//! A small trainer that the end-to-end tests drive through its standard input.

mod settings;

use std::io::BufRead;
use std::sync::atomic::Ordering;

use settings::{quality, ODDS, WEIGHTS};

// daemon: goal: fidelity/rare reaches its target
// daemon: settings::WEIGHTS rare may go from 0.1 to 5.0
fn main() {
    samantha::start!();
    samantha::expose("odds", &ODDS, (22, 600));
    samantha::action("double", "Double a number. Argument: n.", |args| {
        let n = args
            .get(0, "n")
            .and_then(|n| n.as_i64())
            .ok_or("n is missing")?;
        println!("doubling {n}");
        Ok((2 * n).into())
    });
    samantha::on_message(|message| {
        if message.kind == "acted" {
            println!("the program heard: {}", message.kind);
        }
    });
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let (command, rest) = line.split_once(' ').unwrap_or((&line, ""));
        match command {
            "say" => println!("{rest}"),
            "warn" => eprintln!("{rest}"),
            "step" => println!("fidelity/rare: {:.2}  (target 0.95)", quality()),
            "burst" => (0..rest.parse().unwrap()).for_each(|i| println!("count: {i}")),
            "show" => println!(
                "weights={:?} odds={}",
                WEIGHTS.lock().unwrap(),
                ODDS.load(Ordering::Relaxed)
            ),
            "goal" => samantha::goal(rest),
            "panic" => drop(std::thread::spawn(|| panic!("a worker failed")).join()),
            // A forked child has no Samantha, and its end must not touch hers.
            "fork" => unsafe {
                let child = libc::fork();
                if child == 0 {
                    libc::exit(0);
                }
                libc::waitpid(child, std::ptr::null_mut(), 0);
                println!("forked");
            },
            "exit" => std::process::exit(rest.parse().unwrap()),
            _ => return,
        }
    }
}
