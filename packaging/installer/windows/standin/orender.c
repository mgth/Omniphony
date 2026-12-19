/* A stand-in for orender.exe in the installer's tests (test.ps1): it answers
 * `--version` and `check-bridges` as the real one does, without an engine.
 * `check-bridges` reports a bridge when a *bridge*.dll sits in the per-user
 * engine folder, and fails without one. Started with `render`, as the
 * renderer service is, it runs as a Windows service until it is stopped, so
 * the tests can upgrade over a service that is running. With
 * `--standin-start-delay <seconds>` on that command line it stays in
 * START_PENDING that long first, announcing the real renderer's wait hint.
 * With `--standin-fail-start` it stops at once with an error instead of
 * running, as a renderer that cannot open its device would.
 * `hand-remote-files` adds its arguments, as one line, to
 * %ProgramData%\omniphony\standin-hand-remote-files.log, so the tests can
 * tell that the installer called it, and how. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

static SERVICE_STATUS_HANDLE service_handle;

/* orender's own hint while it starts (sys/src/windows.rs). */
#define START_WAIT_HINT_MS 120000

static DWORD start_delay_ms;
static int fail_start;

static void report(DWORD state, DWORD exit_code)
{
    SERVICE_STATUS status = {0};
    status.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
    status.dwCurrentState = state;
    status.dwWin32ExitCode = exit_code;
    status.dwWaitHint = state == SERVICE_START_PENDING ? START_WAIT_HINT_MS : 0;
    status.dwControlsAccepted = state == SERVICE_RUNNING ? SERVICE_ACCEPT_STOP : 0;
    SetServiceStatus(service_handle, &status);
}

static HANDLE stop_event;

static void WINAPI on_control(DWORD control)
{
    if (control == SERVICE_CONTROL_STOP) {
        report(SERVICE_STOP_PENDING, NO_ERROR);
        SetEvent(stop_event);
    }
}

static void WINAPI service_main(DWORD argc, LPSTR *argv)
{
    (void)argc;
    (void)argv;
    service_handle = RegisterServiceCtrlHandlerA("omniphony-renderer", on_control);
    if (!service_handle)
        return;
    if (start_delay_ms) {
        report(SERVICE_START_PENDING, NO_ERROR);
        Sleep(start_delay_ms);
    }
    if (fail_start) {
        report(SERVICE_STOPPED, ERROR_OPEN_FAILED);
        return;
    }
    report(SERVICE_RUNNING, NO_ERROR);
    WaitForSingleObject(stop_event, INFINITE);
    report(SERVICE_STOPPED, NO_ERROR);
}

int main(int argc, char **argv)
{
    if (argc > 1 && !strcmp(argv[1], "render")) {
        SERVICE_TABLE_ENTRYA table[] = {{"omniphony-renderer", service_main}, {NULL, NULL}};
        int i;
        for (i = 2; i < argc; i++) {
            if (!strcmp(argv[i], "--standin-start-delay") && i + 1 < argc)
                start_delay_ms = (DWORD)atoi(argv[i + 1]) * 1000;
            if (!strcmp(argv[i], "--standin-fail-start"))
                fail_start = 1;
        }
        stop_event = CreateEventA(NULL, TRUE, FALSE, NULL);
        /* Fails at once when a console started it: not a service then. */
        if (StartServiceCtrlDispatcherA(table))
            return 0;
        puts("orender stand-in (render, not started as a service)");
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "--version")) {
        puts("omniphony-renderer stand-in");
        puts("liborender ABI: 0.12");
        puts("bridge_api: 0.6.x");
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "hand-remote-files")) {
        char log_path[MAX_PATH];
        FILE *log;
        int i;
        snprintf(log_path, sizeof log_path, "%s\\omniphony\\standin-hand-remote-files.log",
                 getenv("ProgramData"));
        log = fopen(log_path, "a");
        if (!log)
            return 1;
        for (i = 2; i < argc; i++)
            fprintf(log, i > 2 ? " %s" : "%s", argv[i]);
        fputc('\n', log);
        fclose(log);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "check-bridges")) {
        char pattern[MAX_PATH];
        WIN32_FIND_DATAA found;
        HANDLE search;
        puts("host: bridge_api 0.6.x");
        snprintf(pattern, sizeof pattern, "%s\\omniphony\\lib\\*bridge*.dll",
                 getenv("LOCALAPPDATA"));
        search = FindFirstFileA(pattern, &found);
        if (search == INVALID_HANDLE_VALUE) {
            fputs("Error: no decoder bridge found\n", stderr);
            return 1;
        }
        printf("loaded: %s (test)\n", found.cFileName);
        FindClose(search);
        return 0;
    }
    puts("orender stand-in");
    return 0;
}
