using System.IO.Pipes;
using System.Security.Cryptography;
using System.Text;

namespace Seedwell;

/// <summary>
/// Local named-pipe server for QA commands on an isolated <c>--qa-control --state-dir</c> instance.
/// Sending QA commands over this pipe avoids spawning a second GUI <c>Seedwell.exe</c> process per command
/// (which both took ~300 ms per call and caused Windows to flash/steal foreground focus repeatedly during QA).
/// Never started for the user's real app (<see cref="Program.QaControl"/> requires both <c>--qa-control</c> and <c>--state-dir</c>).
/// </summary>
sealed class QaPipe : IDisposable
{
    readonly App app;
    readonly string name;
    readonly CancellationTokenSource cts = new();

    internal QaPipe(App app, string stateDir)
    {
        this.app = app;
        name = PipeName(stateDir);
        _ = Task.Run(ServeLoop);
    }

    internal static string PipeName(string stateDir)
    {
        var norm = Path.TrimEndingDirectorySeparator(Path.GetFullPath(stateDir)).ToLowerInvariant();
        var hash = SHA256.HashData(Encoding.UTF8.GetBytes(norm));
        return "seedwell-qa-" + Convert.ToHexString(hash)[..16].ToLowerInvariant();
    }

    async Task ServeLoop()
    {
        var token = cts.Token;
        while (!token.IsCancellationRequested)
        {
            NamedPipeServerStream? server = null;
            try
            {
                server = new NamedPipeServerStream(
                    name,
                    PipeDirection.InOut,
                    4,
                    PipeTransmissionMode.Byte,
                    PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
                await server.WaitForConnectionAsync(token);
                var conn = server;
                server = null;
                _ = Task.Run(() => Handle(conn, token), token);
            }
            catch (OperationCanceledException)
            {
                server?.Dispose();
                break;
            }
            catch (Exception e)
            {
                server?.Dispose();
                AppLog.Write($"qa pipe error: {e.Message}");
                try { await Task.Delay(50, token); } catch { break; }
            }
        }
    }

    async Task Handle(NamedPipeServerStream conn, CancellationToken token)
    {
        await using (conn)
        {
            try
            {
                using var reader = new BinaryReader(conn, Encoding.UTF8, leaveOpen: true);
                using var writer = new BinaryWriter(conn, Encoding.UTF8, leaveOpen: true);
                int count = reader.ReadInt32();
                if (count < 0 || count > 256) return;
                var words = new string[count];
                for (int i = 0; i < count; i++) words[i] = reader.ReadString();

                string reply;
                if (words is ["--quit"])
                {
                    app.QuitFromAnyThread();
                    reply = "quitting";
                }
                else if (words.Length >= 2 && words[0] == "--async")
                {
                    _ = app.QaViaPipe(words[1..]);
                    reply = "queued";
                }
                else
                {
                    reply = await app.QaViaPipe(words);
                }
                writer.Write(reply);
                writer.Flush();
            }
            catch (Exception e) when (e is EndOfStreamException or IOException or OperationCanceledException)
            {
            }
            catch (Exception e)
            {
                AppLog.Write($"qa pipe request failed: {e.Message}");
            }
        }
    }

    public void Dispose()
    {
        try { cts.Cancel(); } catch { }
        cts.Dispose();
    }
}
