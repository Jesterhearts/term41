"""Run with python3 scripts/test_notifications.py on Linux with dbus-python and PyGObject."""

import os
import subprocess
import sys
import threading

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

SERVICE = "org.freedesktop.Notifications"


class Notifications(dbus.service.Object):
    def __init__(self, bus):
        self.name = dbus.service.BusName(SERVICE, bus, do_not_queue=True)
        super().__init__(bus, "/org/freedesktop/Notifications")
        self.calls = []

    @dbus.service.method(
        SERVICE,
        in_signature="susssasa{sv}i",
        out_signature="u",
        async_callbacks=("reply", "error"),
    )
    def Notify(
        self, app, replace, icon, title, body, actions, hints, expiry, reply, error
    ):
        assert title == "term41: Build" and body == "A &lt; B &amp; C"
        assert hints["urgency"] == 2
        self.calls.append(("notify", int(replace)))
        if expiry == 124:
            return
        if expiry == 123:
            error(
                dbus.exceptions.DBusException(
                    "mock replacement rejected",
                    name="org.freedesktop.DBus.Error.ServiceUnknown",
                )
            )
            return
        if actions:
            assert list(actions) == ["default", "Open", "1", "Details"]
            assert icon == "dialog-information"
            self.ActionInvoked(len(self.calls), "1")
            self.NotificationClosed(len(self.calls), 2)
        reply(replace or len(self.calls))

    @dbus.service.signal(SERVICE, signature="us")
    def ActionInvoked(self, number, action):
        pass

    @dbus.service.signal(SERVICE, signature="uu")
    def NotificationClosed(self, number, reason):
        pass

    @dbus.service.method(SERVICE, in_signature="u", out_signature="")
    def CloseNotification(self, number):
        call = ("close", int(number))
        self.calls.append(call)
        if number == 1 and self.calls.count(call) == 1:
            raise dbus.exceptions.DBusException(
                "mock close rejected",
                name="org.freedesktop.DBus.Error.Failed",
            )


def run_test():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    server = Notifications(dbus.SessionBus())
    loop = GLib.MainLoop()
    child = subprocess.Popen(
        [
            "cargo",
            "test",
            "--locked",
            "-p",
            "term41",
            "--bin",
            "term41",
            "named_notifications_are_scoped_to_the_tab",
            "--",
            "--ignored",
        ],
        env=dict(os.environ, TERM41_MOCK_NOTIFICATIONS="1"),
    )

    def quit_when_done():
        child.wait()
        GLib.idle_add(loop.quit)

    threading.Thread(target=quit_when_done).start()
    loop.run()
    assert child.returncode == 0
    assert server.calls == [
        ("notify", 0),
        ("notify", 0),
        ("notify", 1),
        ("notify", 1),
        ("close", 1),
        ("close", 1),
        ("close", 2),
        ("notify", 0),
        ("notify", 0),
        ("notify", 9),
        ("notify", 0),
    ], server.calls


if __name__ == "__main__":
    # Keep the mock service and all test traffic off the user's desktop bus.
    if sys.argv[1:] == ["--private-session"]:
        run_test()
    else:
        os.execlp(
            "dbus-run-session",
            "dbus-run-session",
            "--",
            sys.executable,
            __file__,
            "--private-session",
        )
