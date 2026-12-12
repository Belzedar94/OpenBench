from math import comb


def configs(w, b):
    return comb(48, w) * comb(48 - w, b)


print("men pawns pawn_configs raw_positions(2 stm) sym/2  GB@2bit(sym)  GB@0.15bit(sym)")
for n in range(1, 11):
    tot = sum(configs(w, n - w) for w in range(0, min(n, 8) + 1) if n - w <= 8)
    kings = (64 - n) * (63 - n)
    pos = tot * kings * 2
    print(n + 2, n, f"{tot:.3e}", f"{pos:.3e}", f"{pos / 2:.3e}",
          round(pos / 2 * 2 / 8 / 1e9, 1), round(pos / 2 * 0.15 / 8 / 1e9, 2))

print()
for w, b, size in ((2, 2, 137376784), (3, 1, 49595024), (4, 0, 420944), (2, 1, 8894992),
                   (3, 0, 40016), (1, 1, 239056), (2, 0, 3472), (1, 0, 7248)):
    n = w + b
    # a Syzygy file covers both colour assignments of an asymmetric class by colour-flip
    c = configs(w, b) * (1 if w == b else 2)
    kings = (64 - n) * (63 - n)
    pos = c * kings * 2
    name = "K" + "P" * w + "vK" + "P" * b
    print(f"{name:8s} pawn configs {c:.3e}  positions {pos:.3e}  file {size / 1e6:8.2f} MB  "
          f"bits/position {size * 8 / pos:.4f}  bytes/pawn-config {size / c:.2f}")
