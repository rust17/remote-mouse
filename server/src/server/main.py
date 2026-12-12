import argparse
import signal
import sys
import threading

from loguru import logger

from server.config import DEFAULT_PORT, configure_logging
from server.services.manager import ServiceManager
from server.services.mdns import MDNSResponder
from server.ui.tray_icon import TrayIcon


def parse_args():
    parser = argparse.ArgumentParser(description="Remote Mouse Server")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT, help="Port to listen on")
    parser.add_argument("--log", action="store_true", help="Enable file logging")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--enable-uac", action="store_true")
    group.add_argument("--disable-uac", action="store_true")
    return parser.parse_args()


def _ensure_windows_uac():
    if sys.platform != "win32" or not getattr(sys, "frozen", False):
        return
    from server.windows.input import status
    from server.windows.manage import change

    if status() == "enabled":
        return
    try:
        change(True)
    except (OSError, RuntimeError) as error:
        logger.warning("Default UAC mouse setup did not finish: {}", error)


def main():
    args = parse_args()

    if getattr(args, "enable_uac", False) or getattr(args, "disable_uac", False):
        from server.windows.manage import change

        try:
            change(args.enable_uac)
        except (OSError, RuntimeError):
            sys.exit(1)
        return

    # Initial logging configuration
    configure_logging(args.log)
    logger.info(f"Application starting... (Port: {args.port}, Log: {args.log})")

    # 1. Initialize Service Manager
    # Pass initial debug state
    service_manager = ServiceManager(port=args.port, debug=args.log)

    # 2. Helper to handle logging toggle from Tray
    def on_log_toggle(enabled: bool):
        # Update global logging configuration
        configure_logging(enabled)
        # Update ServiceManager state (will take effect on next restart)
        service_manager.set_debug(enabled)

    # 3. Get Local IP for Tray (using a temporary mDNS instance)
    temp_mdns = MDNSResponder(port=args.port)
    local_ip = temp_mdns.get_local_ip()
    # No need to register, just need the IP logic.

    # 4. Initialize Tray Icon
    tray = TrayIcon(
        port=args.port,
        ip_address=local_ip,
        on_exit_callback=service_manager.stop,
        restart_callback=service_manager.restart,
        on_log_toggle_callback=on_log_toggle,
        initial_logging_state=args.log,
    )

    def on_terminate(signum, frame=None):
        service_manager.stop()
        if tray.icon is not None:
            tray.icon.stop()
        else:
            raise SystemExit(0)

    # Cocoa's native event loop needs the Mach signal bridge used by pystray.
    signal_registry = signal
    if sys.platform == "darwin":
        from PyObjCTools import MachSignals

        signal_registry = MachSignals
    previous_terminate = signal_registry.signal(signal.SIGTERM, on_terminate)
    try:
        # 5. Start Services (mDNS + Web Server)
        service_manager.start()

        if sys.platform == "win32" and getattr(sys, "frozen", False):
            threading.Thread(target=_ensure_windows_uac, daemon=True).start()

        # 6. Start Tray Icon (Main Thread Blocking)
        tray.run()

        # When tray.run() returns (after Stop/Exit clicked)
        logger.info("Application exited gracefully.")
        sys.exit(0)

    except KeyboardInterrupt:
        logger.info("Application interrupted; stopping services")
    except Exception as e:
        logger.critical(f"Unhandled exception in main: {e}", exc_info=True)
        sys.exit(1)
    finally:
        service_manager.stop()
        signal_registry.signal(signal.SIGTERM, previous_terminate)


if __name__ == "__main__":
    main()
