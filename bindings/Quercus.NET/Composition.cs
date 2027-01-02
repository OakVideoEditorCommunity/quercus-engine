#nullable enable
using System;
using System.IO;
using System.Runtime.InteropServices;

namespace Quercus;

/// <summary>Immutable composition loaded from a Quercus v1 document.</summary>
public sealed unsafe partial class Composition : SafeHandle
{
    private Composition(nint pointer) : base(IntPtr.Zero, true) => SetHandle(pointer);
    public override bool IsInvalid => handle == IntPtr.Zero;

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_load")]
    private static partial nint LoadNative(byte* data, nuint length);

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_release")]
    private static partial void Release(nint pointer);

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_copy")]
    private static partial nuint CopyNative(Composition scene, uint operation, int num, int den,
        byte* frames, nuint length, byte* output, nuint capacity);

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_query")]
    private static partial nuint QueryNative(uint kind, byte* input, nuint length, byte* output, nuint capacity);

    private static byte[]? Query(uint kind, string text)
    {
        if (text.Length is 0 or >4096) return null;
        var input = System.Text.Encoding.UTF8.GetBytes(text);
        fixed (byte* src = input)
        {
            Span<byte> buffer = stackalloc byte[1024];
            nuint size;
            fixed (byte* dst = buffer)
                size = QueryNative(kind,src,(nuint)input.Length,dst,(nuint)buffer.Length);
            if (size == 0) return null;
            if (size <= (nuint)buffer.Length) return buffer[..(int)size].ToArray();
            var result = new byte[checked((int)size)];
            fixed (byte* dst = result)
                return QueryNative(kind,src,(nuint)input.Length,dst,size) == size ? result : null;
        }
    }

    public static byte[]? ParseExpression(string text) => Query(0,text);
    public static byte[]? EffectInputs(string typeId) => Query(1,typeId);

    protected override bool ReleaseHandle()
    {
        Release(handle);
        return true;
    }

    public static Composition Load(ReadOnlySpan<byte> json)
    {
        fixed (byte* data = json)
        {
            nint pointer = LoadNative(data, (nuint)json.Length);
            if (pointer == 0) throw new InvalidDataException("Invalid composition document.");
            return new Composition(pointer);
        }
    }

    public byte[] Save() => Copy(0, 0, 1, default);
    public byte[] Plan(int num, int den) => Copy(1, num, den, default);
    /// <summary>JSON pairs of layer ID and source-to-canvas 2x3 matrix.</summary>
    public byte[] Transforms(int num, int den) => Copy(3, num, den, default);
    /// <summary>Local property values in paint order, including interpolation and expressions.</summary>
    public byte[] Properties(int num, int den) => Copy(4, num, den, default);
    /// <summary>Signed scalar rates for keyed channels in local units per second.</summary>
    public byte[] Velocities(int num, int den) => Copy(5, num, den, default);
    /// <summary>Source-local ink rectangle followed by unwrapped layout dimensions.</summary>
    public (int X, int Y, int Width, int Height, int LayoutWidth, int LayoutHeight) TextBounds(int index, int num, int den)
    {
        Span<byte> input = stackalloc byte[4];
        System.Buffers.Binary.BinaryPrimitives.WriteInt32LittleEndian(input, index);
        var data = Copy(6, num, den, input);
        int Read(int at) => System.Buffers.Binary.BinaryPrimitives.ReadInt32LittleEndian(data.AsSpan(at * 4));
        return (Read(0), Read(1), Read(2), Read(3), Read(4), Read(5));
    }
    public byte[] Render(int num, int den, ReadOnlySpan<byte> rgba) => Copy(2, num, den, rgba);

    private byte[] Copy(uint operation, int num, int den, ReadOnlySpan<byte> frames)
    {
        fixed (byte* input = frames)
        {
            nuint size = CopyNative(this, operation, num, den, input, (nuint)frames.Length, null, 0);
            if (size == 0) throw new InvalidDataException("Cannot sample composition at this time.");
            var result = new byte[checked((int)size)];
            fixed (byte* output = result)
            {
                if (CopyNative(this, operation, num, den, input, (nuint)frames.Length, output, size) != size)
                    throw new InvalidDataException("Composition rendering failed. Check input frames and time.");
            }
            return result;
        }
    }
}

public sealed unsafe partial class Composition
{
    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_import_aep")]
    private static partial nuint ImportNative(byte* data, nuint length, byte* output, nuint capacity);

    /// <summary>Read binary AEP data. Returns JSON containing scenes, media hints and warnings.</summary>
    public static byte[] ImportAep(ReadOnlySpan<byte> data)
    {
        fixed (byte* input = data)
        {
            nuint length = ImportNative(input, (nuint)data.Length, null, 0);
            if (length == 0) throw new InvalidDataException("Invalid AEP or no supported composition.");
            var result = new byte[checked((int)length)];
            fixed (byte* output = result)
            {
                if (ImportNative(input, (nuint)data.Length, output, length) != length)
                    throw new InvalidDataException("Inconsistent AEP import.");
            }
            return result;
        }
    }

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_new")]
    private static partial nint Bind(Composition scene, byte* json, nuint length, uint cacheMiB);

    /// <summary>Bind approved paths by media name. The player owns its snapshot.</summary>
    public CompositionPlayer CreatePlayer(ReadOnlySpan<byte> bindings, uint cacheMiB = 128)
    {
        fixed (byte* json = bindings)
        {
            var pointer = Bind(this, json, (nuint)bindings.Length, cacheMiB);
            if (pointer == 0) throw new InvalidDataException("Invalid media bindings or cache size.");
            return new CompositionPlayer(pointer);
        }
    }
}

/// <summary>Use one player per playback or export worker.</summary>
public sealed unsafe partial class CompositionPlayer : SafeHandle
{
    /// <summary>OR with the MiB budget for a private, snapshot-scoped disk cache.</summary>
    public const uint DiskCacheFlag = 1u << 31;

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_replace")]
    private static partial int ReplaceNative(CompositionPlayer player, Composition scene, byte* json, nuint length, uint cacheMiB);

    /// <summary>Keep GPU pipelines, discard cached frames and media readers. Reject during export.</summary>
    public void Replace(Composition scene, ReadOnlySpan<byte> bindings, uint cacheMiB = 128)
    {
        fixed (byte* json = bindings)
            if (ReplaceNative(this, scene, json, (nuint)bindings.Length, cacheMiB) != 1)
                throw Failure();
    }

    internal CompositionPlayer(nint value) : base(IntPtr.Zero, true) => SetHandle(value);
    public override bool IsInvalid => handle == IntPtr.Zero;

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_release")]
    private static partial void Release(nint pointer);

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_copy")]
    private static partial nuint Copy(CompositionPlayer player, int n, int d, uint divider, byte* output, nuint length);

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_export")]
    private static partial int Export(CompositionPlayer player, uint action, byte* path, nuint length, int n, int d);

    protected override bool ReleaseHandle()
    {
        Release(handle);
        return true;
    }

    private IOException Failure()
    {
        nuint length = Copy(this, 0, 0, 1, null, 0);
        var message = new byte[checked((int)length)];
        fixed (byte* output = message)
            Copy(this, 0, 0, 1, output, length);
        return new IOException(System.Text.Encoding.UTF8.GetString(message));
    }

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_backend")]
    private static partial nuint Name(CompositionPlayer player, byte* dst, nuint capacity);

    public string Backend
    {
        get
        {
            var bytes = new byte[checked((int)Name(this, null, 0))];
            fixed (byte* dst = bytes)
            {
                int length = checked((int)Name(this, dst, (nuint)bytes.Length));
                return System.Text.Encoding.UTF8.GetString(bytes, 0, length);
            }
        }
    }

    [LibraryImport("quercus_engine", EntryPoint = "quercus_composition_player_audio")]
    private static partial nuint Mix(CompositionPlayer player, long start, float* dst, nuint capacity);

    /// <summary>Mix up to ten seconds of interleaved stereo at 48 kHz.</summary>
    public void Audio(long startSample, Span<float> stereo)
    {
        fixed (float* dst = stereo)
            if (Mix(this, startSample, dst, (nuint)stereo.Length) == 0)
                throw Failure();
    }

    public int FrameBytes => PreviewBytes(1);
    public int PreviewBytes(uint divider) => divider is 1 or 2 or 4 or 8
        ? checked((int)Copy(this, 0, 1, divider, null, 0))
        : throw new ArgumentOutOfRangeException(nameof(divider));

    public void Render(int numerator, int denominator, Span<byte> rgba, uint divider = 1)
    {
        if (denominator <= 0) throw new ArgumentOutOfRangeException(nameof(denominator));
        if (rgba.Length != PreviewBytes(divider)) throw new ArgumentException("Expected one RGBA8 canvas.", nameof(rgba));
        fixed (byte* output = rgba)
            if (Copy(this, numerator, denominator, divider, output, (nuint)rgba.Length) != (nuint)rgba.Length)
                throw Failure();
    }

    [LibraryImport("quercus_engine",EntryPoint="quercus_composition_player_pixel")]
    private static partial nuint Pixel(CompositionPlayer player,int n,int d,uint scale,uint x,uint y,byte* dst);

    /// <summary>Read one straight sRGB pixel at preview resolution.</summary>
    public byte[] SamplePixel(int n,int d,uint scale,int x,int y)
    {
        if (d <= 0) throw new ArgumentOutOfRangeException(nameof(d));
        var pixel = new byte[4];
        fixed (byte* dst = pixel)
            if (Pixel(this,n,d,scale,checked((uint)x),checked((uint)y),dst) != 4)
                throw Failure();
        return pixel;
    }

    /// <summary>Opaque F32 display RGB over black, in sRGB or BT.2020/PQ. Alpha is unused.</summary>
    public void RenderDisplay(int numerator, int denominator, Span<float> rgba, uint divider = 1, bool pq = false)
    {
        if (denominator <= 0) throw new ArgumentOutOfRangeException(nameof(denominator));
        if (rgba.Length != PreviewBytes(divider)) throw new ArgumentException("Expected one RGBA F32 canvas.", nameof(rgba));
        uint request = divider | (pq ? 0x200u : 0x100u);
        nuint bytes = (nuint)rgba.Length * sizeof(float);
        fixed (float* output = rgba)
            if (Copy(this, numerator, denominator, request, (byte*)output, bytes) != bytes)
                throw Failure();
    }

    /// <summary>Call on a worker thread. The destination must be a new MP4 path.</summary>
    public void ExportVideo(string path, int fpsNumerator, int fpsDenominator,
        System.Threading.CancellationToken token = default, IProgress<double>? progress = null)
    {
        token.ThrowIfCancellationRequested();
        var name = System.Text.Encoding.UTF8.GetBytes(path);
        int total;
        fixed (byte* p = name)
            total = Export(this, 0, p, (nuint)name.Length, fpsNumerator, fpsDenominator);
        if (total < 0) throw Failure();
        try
        {
            int remaining;
            do
            {
                token.ThrowIfCancellationRequested();
                remaining = Export(this, 1, null, 0, 0, 1);
                if (remaining < 0) throw Failure();
                progress?.Report(1.0 - (double)remaining / total);
            } while (remaining > 0);
        }
        catch
        {
            Export(this, 2, null, 0, 0, 1);
            throw;
        }
    }
}
