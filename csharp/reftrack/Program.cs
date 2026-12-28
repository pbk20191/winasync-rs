using System;
using System.Runtime.CompilerServices;
using System.Threading.Tasks;
using Pbk20191.WinAsync.Comio;

// What the .NET collector can and cannot see through a comio event.
//
// A handler that captures its own listener is a cycle through native code:
// listener (RCW) -> native listener -> handler (CCW) -> closure -> listener.
// Each check prints what happened; the last line is the verdict a test
// harness greps for.

static class P
{
    static void Collect()
    {
        for (int i = 0; i < 5; i++)
        {
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, blocking: true);
            GC.WaitForPendingFinalizers();
        }
    }

    sealed class Probe { }

    // 1. An idle listener whose handler captures it. Nothing native can
    //    raise the event, so nothing but the cycle holds it.
    [MethodImpl(MethodImplOptions.NoInlining)]
    static WeakReference IdleCycle()
    {
        var listener = new NamedPipeConnectionListener();
        var probe = new Probe();
        listener.ConnectionReceived += (s, e) => { GC.KeepAlive(listener); GC.KeepAlive(probe); };
        return new WeakReference(probe);
    }

    // 2. A handler nothing managed holds but the event, on a listener the
    //    caller keeps: it must survive collections and still be called.
    [MethodImpl(MethodImplOptions.NoInlining)]
    static (NamedPipeConnectionListener, TaskCompletionSource<bool>) HeldListener()
    {
        var listener = new NamedPipeConnectionListener();
        var tcs = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        listener.ConnectionReceived += (s, e) => tcs.TrySetResult(true);
        return (listener, tcs);
    }

    // 3. A bound listener, handler capturing it, dropped by the caller: it
    //    is accepting, so it stays and the handler is still called.
    [MethodImpl(MethodImplOptions.NoInlining)]
    static async Task<(WeakReference, TaskCompletionSource<bool>)> ListeningCycle(string pipe)
    {
        var listener = new NamedPipeConnectionListener();
        var probe = new Probe();
        var tcs = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        listener.ConnectionReceived += (s, e) => { GC.KeepAlive(listener); GC.KeepAlive(probe); tcs.TrySetResult(true); };
        await listener.BindAsync(pipe);
        return (new WeakReference(probe), tcs);
    }

    static async Task<int> Main()
    {
        var idle = IdleCycle();
        Collect();
        Console.WriteLine($"idle cycle collected: {!idle.IsAlive}");

        var (held, heldFired) = HeldListener();
        Collect();
        var pipe2 = $@"\\.\pipe\comio_rt2_{Environment.ProcessId}";
        await held.BindAsync(pipe2);
        Collect();
        var c2 = await new NamedPipeConnector().ConnectAsync(pipe2);
        bool heldOk = await Task.WhenAny(heldFired.Task, Task.Delay(5000)) == heldFired.Task;
        Console.WriteLine($"held listener's handler survived and fired: {heldOk}");
        GC.KeepAlive(held);

        var pipe3 = $@"\\.\pipe\comio_rt3_{Environment.ProcessId}";
        var (listening, listeningFired) = await ListeningCycle(pipe3);
        Collect();
        Console.WriteLine($"listening cycle kept: {listening.IsAlive}");
        var c3 = await new NamedPipeConnector().ConnectAsync(pipe3);
        bool listeningOk = await Task.WhenAny(listeningFired.Task, Task.Delay(5000)) == listeningFired.Task;
        Console.WriteLine($"listening cycle's handler fired: {listeningOk}");
        GC.KeepAlive(c2); GC.KeepAlive(c3);

        bool ok = !idle.IsAlive && heldOk && listening.IsAlive && listeningOk;
        Console.WriteLine(ok ? "REFTRACK-OK" : "REFTRACK-FAIL");
        return ok ? 0 : 1;
    }
}
