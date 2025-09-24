mod app;
mod daemon;
mod display;

use {
    crate::{
        app::{
            ApplyResponse, Cli, Command, FEATURE_COMBINED, MAX_COMBINED_ABSOLUTE, SetArgs,
            VCP_BRIGHTNESS, VCP_CONTRAST, ValueChange, apply_change, list_displays,
        },
        daemon::run_daemon,
    },
    anyhow::Result,
    clap::Parser,
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Daemon => run_daemon(),
        Command::List => run_list(),
        Command::Brightness(args) => run_adjust(VCP_BRIGHTNESS, &args),
        Command::Contrast(args) => run_adjust(VCP_CONTRAST, &args),
        Command::Combined(args) => run_combined(&args),
    }
}

fn run_list() -> Result<()> {
    let records = list_displays()?;
    if records.is_empty() {
        println!("No displays detected.");
        return Ok(());
    }

    let mut supported: Vec<_> = records.iter().filter(|rec| rec.supported).collect();
    supported.sort_by_key(|rec| rec.index);
    let unsupported: Vec<_> = records.iter().filter(|rec| !rec.supported).collect();

    let print_detail = |label: &str, value: &str| {
        println!("     {label:<7}: {value}");
    };

    if !supported.is_empty() {
        println!("Supported displays:");
        for record in &supported {
            let record = *record;
            let number = record
                .index
                .map(|idx| idx + 1)
                .expect("supported display missing index");
            match &record.id {
                Some(id) => println!(" {}. {} [{}]", number, record.friendly_name, id),
                None => println!(" {}. {}", number, record.friendly_name),
            }
            print_detail("Devnode", &record.devnode);
            print_detail("Sysfs", &record.sysfs_path);
            if let Some(bus) = &record.bus_name {
                print_detail("Bus", bus);
            }
            if let Some(make) = &record.make {
                print_detail("Make", make);
            }
            if let Some(model) = &record.model {
                print_detail("Model", model);
            }
            if let Some(serial) = &record.serial {
                print_detail("Serial", serial);
            }
            println!();
        }
    }

    if !unsupported.is_empty() {
        println!("Unsupported displays:");
        for record in unsupported {
            println!(" - {}", record.friendly_name);
            if let Some(reason) = &record.unsupported_reason {
                print_detail("Reason", reason);
            }
            print_detail("Devnode", &record.devnode);
            print_detail("Sysfs", &record.sysfs_path);
            if let Some(bus) = &record.bus_name {
                print_detail("Bus", bus);
            }
            if let Some(make) = &record.make {
                print_detail("Make", make);
            }
            if let Some(model) = &record.model {
                print_detail("Model", model);
            }
            if let Some(serial) = &record.serial {
                print_detail("Serial", serial);
            }
            println!();
        }
    }

    Ok(())
}

fn run_adjust(feature: u8, args: &SetArgs) -> Result<()> {
    let change = ValueChange::parse(&args.value)?;
    let responses = apply_change(feature, &change, &args.displays, args.fast, args.verbose)?;
    print_apply_responses(&responses, args.verbose);
    Ok(())
}

fn run_combined(args: &SetArgs) -> Result<()> {
    let change = ValueChange::parse_with_max(&args.value, MAX_COMBINED_ABSOLUTE)?;
    let responses = apply_change(
        FEATURE_COMBINED,
        &change,
        &args.displays,
        args.fast,
        args.verbose,
    )?;
    print_apply_responses(&responses, args.verbose);
    Ok(())
}

fn print_apply_responses(responses: &[ApplyResponse], verbose: bool) {
    for response in responses {
        if response.success {
            if verbose {
                println!("{}: {}", response.display, response.message);
            } else {
                println!("{}", response.message);
            }
        } else {
            let line = format!("{}: {}", response.display, response.message);
            eprintln!("{line}");
        }
    }
}
