//! vmmbox: hardware-accelerated Linux distro VMs that mirror your user account
//! and share your home directory, on top of QEMU.

mod android;
mod bundle;
mod checksum;
mod cloudinit;
mod commands;
mod cpu;
mod distro;
mod fsd;
mod gui;
mod host;
mod http;
mod image;
mod paths;
mod proc;
mod qemu;
mod qemu_pins;
mod qmp;
mod resources;
mod share;
mod ssh;
mod stop;
#[cfg(test)]
mod testutil;
mod timing;
mod tools;
mod util;
#[cfg(target_os = "macos")]
mod virtiofs;
mod vm;

use clap::{Parser, Subcommand};
use distro::ImageRef;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "vmmbox", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Shut a VM down
    Stop {
        /// Stop it at once, without asking the guest to shut down. Data it has
        /// not written yet is lost
        #[arg(short, long)]
        force: bool,
        /// Distro name of the VM
        #[arg(value_parser = ImageRef::existing)]
        name: ImageRef,
    },
    /// Run a command in a VM as your user, in your current directory. The VM is
    /// pulled, created and started first if need be; with no command, that is
    /// all. GUI apps (e.g. google-chrome) open as windows on your desktop.
    // `exec` was this command's name in 0.1.x; it keeps working, unlisted.
    #[command(alias = "exec")]
    Run {
        /// Open as a GUI app even if vmmbox doesn't recognise the command as one
        /// (needed to start GUI apps from a shell: `run --gui ubuntu bash`)
        #[arg(long, requires = "command")]
        gui: bool,
        /// Never forward windows; run as a plain terminal command
        #[arg(long, conflicts_with = "gui", requires = "command")]
        no_gui: bool,
        /// Also give the app an X server, for software with no Wayland support.
        /// Automatic for VLC and the classic X utilities. Implies --gui
        #[arg(long, conflicts_with = "no_gui", requires = "command")]
        x11: bool,
        /// Distro, optionally with a version: distro[:version]
        name: ImageRef,
        /// Command and arguments to run (none: just start the VM)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List pulled images
    Images,
    /// Download a distro's cloud image (e.g. ubuntu, ubuntu:24.04, fedora:44)
    Pull {
        /// Distro, optionally with a version: distro[:version]
        image: ImageRef,
        /// Accept the licence of an image that has one (android): read it first, it is
        /// never accepted for you
        #[arg(long)]
        accept_license: bool,
    },
    /// Remove a pulled image (VMs made from it are unaffected)
    Rmi {
        /// Distro, optionally with a version: distro[:version]
        #[arg(value_parser = ImageRef::existing)]
        image: ImageRef,
    },
    /// Remove a VM and its disk (the pulled image is kept; see `rmi`)
    Rm {
        /// Stop the VM first if it is running
        #[arg(short, long)]
        force: bool,
        /// Distro name of the VM
        #[arg(value_parser = ImageRef::existing)]
        name: ImageRef,
    },
    /// Install the QEMU that vmmbox ships, if there is one for this machine
    Setup,
    /// Serve a directory to a VM over virtio-fs (started by vmmbox itself)
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    Virtiofsd {
        /// vhost-user socket QEMU connects to
        #[arg(long)]
        socket: std::path::PathBuf,
        /// Directory to share
        #[arg(long)]
        root: std::path::PathBuf,
        /// Log what the server does
        #[arg(long)]
        debug: bool,
    },
    /// List the VMs you have created, running or not
    #[command(visible_alias = "list")]
    Ls {
        /// Print one JSON array for programs to read, instead of a table
        #[arg(long)]
        json: bool,
    },
    /// List running VMs
    Ps {
        /// Show stopped VMs too
        #[arg(short, long)]
        all: bool,
        /// Print one JSON array for programs to read, instead of a table
        #[arg(long)]
        json: bool,
    },
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        Command::Stop { force, name } => commands::stop(&name, force).map(|()| 0),
        Command::Run {
            gui,
            no_gui,
            x11,
            name,
            command,
        } => {
            let mode = match (gui || x11, no_gui) {
                (true, _) => commands::GuiMode::Always,
                (_, true) => commands::GuiMode::Never,
                _ => commands::GuiMode::Auto,
            };
            commands::run(&name, &command, mode, x11)
        }
        Command::Images => commands::images().map(|()| 0),
        Command::Pull {
            image,
            accept_license,
        } => commands::pull(&image, accept_license).map(|()| 0),
        Command::Setup => commands::setup().map(|()| 0),
        #[cfg(target_os = "macos")]
        Command::Virtiofsd {
            socket,
            root,
            debug,
        } => virtiofs::serve(&socket, &root, debug).map(|()| 0),
        Command::Ls { json } => commands::ps(true, json).map(|()| 0),
        Command::Ps { all, json } => commands::ps(all, json).map(|()| 0),
        Command::Rmi { image } => commands::rmi(&image).map(|()| 0),
        Command::Rm { force, name } => commands::rm(&name, force).map(|()| 0),
    }
}

fn main() -> ExitCode {
    timing::init();
    match run(Cli::parse()) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("vmmbox: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Command {
        let mut argv = vec!["vmmbox"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).unwrap().command
    }

    #[test]
    fn the_cli_definition_is_consistent() {
        // Catches duplicate names and aliases.
        Cli::command().debug_assert();
    }

    #[test]
    fn setup_takes_no_arguments() {
        assert!(matches!(parse(&["setup"]), Command::Setup));
        assert!(Cli::try_parse_from(["vmmbox", "setup", "extra"]).is_err());
    }

    #[test]
    fn ls_and_list_both_list_created_vms() {
        assert!(matches!(parse(&["ls"]), Command::Ls { json: false }));
        assert!(matches!(parse(&["list"]), Command::Ls { json: false }));
    }

    #[test]
    fn ps_and_ls_take_json() {
        assert!(matches!(
            parse(&["ls", "--json"]),
            Command::Ls { json: true }
        ));
        assert!(matches!(
            parse(&["list", "--json"]),
            Command::Ls { json: true }
        ));
        assert!(matches!(
            parse(&["ps", "--json"]),
            Command::Ps {
                all: false,
                json: true
            }
        ));
        assert!(matches!(
            parse(&["ps", "-a", "--json"]),
            Command::Ps {
                all: true,
                json: true
            }
        ));
    }

    #[test]
    fn run_takes_a_vm_and_a_command() {
        let Command::Run {
            gui,
            no_gui,
            x11,
            name,
            command,
        } = parse(&["run", "ubuntu:24.04", "ls", "-la"])
        else {
            panic!("not run");
        };
        assert!(!gui && !no_gui && !x11);
        assert_eq!(name.distro.name, "ubuntu");
        assert_eq!(command, ["ls", "-la"]);
        assert!(matches!(
            parse(&["run", "--gui", "ubuntu", "bash"]),
            Command::Run { gui: true, .. }
        ));
    }

    #[test]
    fn run_with_only_a_vm_has_no_command() {
        for (arg, version) in [("fedora", None), ("fedora:44", Some("44"))] {
            let Command::Run { name, command, .. } = parse(&["run", arg]) else {
                panic!("not run");
            };
            assert_eq!(name.version.as_deref(), version);
            assert!(command.is_empty());
        }
    }

    #[test]
    fn gui_flags_need_a_command_to_apply_to() {
        for flag in ["--gui", "--no-gui", "--x11"] {
            assert!(Cli::try_parse_from(["vmmbox", "run", flag, "fedora"]).is_err());
            assert!(Cli::try_parse_from(["vmmbox", "run", flag, "fedora", "bash"]).is_ok());
        }
    }

    #[test]
    fn start_is_gone() {
        assert!(Cli::command().find_subcommand("start").is_none());
    }

    #[test]
    fn x11_is_a_flag_that_cannot_be_combined_with_no_gui() {
        assert!(matches!(
            parse(&["run", "--x11", "fedora", "xeyes"]),
            Command::Run { x11: true, .. }
        ));
        let argv = ["vmmbox", "run", "--x11", "--no-gui", "fedora", "xeyes"];
        assert!(Cli::try_parse_from(argv).is_err());
    }

    #[test]
    fn exec_still_works_as_the_old_name_but_is_not_advertised() {
        assert!(matches!(
            parse(&["exec", "ubuntu", "bash"]),
            Command::Run { .. }
        ));
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("run "), "{help}");
        assert!(!help.contains("exec"), "{help}");
    }

    #[test]
    fn ps_still_lists_only_running_vms_unless_asked() {
        assert!(matches!(parse(&["ps"]), Command::Ps { all: false, .. }));
        assert!(matches!(
            parse(&["ps", "-a"]),
            Command::Ps { all: true, .. }
        ));
        assert!(matches!(
            parse(&["ps", "--all"]),
            Command::Ps { all: true, .. }
        ));
    }

    #[test]
    fn images_and_rmi_take_the_forms_pull_does() {
        assert!(matches!(parse(&["images"]), Command::Images));
        assert!(matches!(
            parse(&["rmi", "ubuntu:24.04"]),
            Command::Rmi { .. }
        ));
        assert!(matches!(parse(&["rmi", "fedora"]), Command::Rmi { .. }));
        let old = "agenticlinux:dropped-kde";
        assert!(matches!(parse(&["rmi", old]), Command::Rmi { .. }));
        assert!(matches!(parse(&["rm", old]), Command::Rm { .. }));
        assert!(matches!(
            parse(&["stop", old]),
            Command::Stop { force: false, .. }
        ));
        assert!(matches!(
            parse(&["stop", "--force", old]),
            Command::Stop { force: true, .. }
        ));
        assert!(Cli::try_parse_from(["vmmbox", "pull", old]).is_err());
    }
}
