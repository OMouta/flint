using System.Runtime.InteropServices;

namespace Flint.Ipc.Tests;

/// <summary>
/// Synthesises key presses so a test can trigger a real global hotkey.
/// </summary>
/// <remarks>
/// This is the only way to prove the chain from Windows through the core to the client
/// actually connects. It injects into the live desktop session, so tests using it pick
/// shortcuts nothing else would react to.
/// </remarks>
internal static class KeyboardInput
{
    private const uint InputKeyboard = 1;
    private const uint KeyEventKeyUp = 0x0002;

    public const ushort VkControl = 0x11;
    public const ushort VkShift = 0x10;
    public const ushort VkMenu = 0x12; // Alt
    public const ushort VkF19 = 0x82;

    /// <summary>Presses <paramref name="keys"/> together, then releases them in reverse.</summary>
    public static void Press(params ushort[] keys)
    {
        var sequence = new List<INPUT>(keys.Length * 2);

        foreach (var key in keys)
        {
            sequence.Add(KeyInput(key, up: false));
        }

        for (var i = keys.Length - 1; i >= 0; i--)
        {
            sequence.Add(KeyInput(keys[i], up: true));
        }

        var events = sequence.ToArray();
        var sent = SendInput((uint)events.Length, events, Marshal.SizeOf<INPUT>());

        if (sent != events.Length)
        {
            throw new InvalidOperationException(
                $"SendInput delivered {sent} of {events.Length} events (error {Marshal.GetLastWin32Error()})");
        }
    }

    private static INPUT KeyInput(ushort key, bool up) => new()
    {
        Type = InputKeyboard,
        Data = new INPUTUNION
        {
            Keyboard = new KEYBDINPUT
            {
                Vk = key,
                Scan = 0,
                Flags = up ? KeyEventKeyUp : 0,
                Time = 0,
                ExtraInfo = IntPtr.Zero,
            },
        },
    };

    [DllImport("user32.dll", SetLastError = true)]
    private static extern uint SendInput(uint count, INPUT[] inputs, int size);

    [StructLayout(LayoutKind.Sequential)]
    private struct INPUT
    {
        public uint Type;
        public INPUTUNION Data;
    }

    [StructLayout(LayoutKind.Explicit)]
    private struct INPUTUNION
    {
        [FieldOffset(0)]
        public KEYBDINPUT Keyboard;

        // The union is as large as its biggest member; MOUSEINPUT is larger than KEYBDINPUT,
        // so this reserves the right size without needing the full declaration.
        [FieldOffset(0)]
        private readonly MOUSEPADDING _padding;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct KEYBDINPUT
    {
        public ushort Vk;
        public ushort Scan;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MOUSEPADDING
    {
        public int Dx;
        public int Dy;
        public uint Data;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }
}
