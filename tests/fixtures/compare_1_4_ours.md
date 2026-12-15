## Cross-Dump Growth

_How the reachable heap grew across a time series of dumps of the same application (first = baseline, last = current)._

### Reports

- `r1` = dump_1_mnemonics.hprof
- `r2` = dump_4_philosophers.hprof

**Verdict:** Heap grew 3.3% (+376.5 KB shallow); largest driver `scala.concurrent.stm.ccstm.InTxnImpl` (+3.7 MB retained). Gross retained churn: +13.2 MB grown / 34.1 MB reclaimed across steps. 2 new suspects.

### Headline Totals

- **Δ Objects (r1→rN):** −98,418
- **Δ Shallow heap (r1→rN):** +376.5 KB
- **Gross growth (classes that grew, r1→rN):** +13.2 MB
- **Gross reclaimed (classes that shrank, r1→rN):** −34.1 MB
- **Gross Retained churn (growth + reclaimed, r1→rN):** +47.2 MB
- **Net Δ Retained (all classes, r1→rN):** −20.9 MB

### Growth Leaders (by peak−baseline retained)

| Class                                                                 |       r1 |       r2 |  Δ(r1→rN) |
| --------------------------------------------------------------------- | -------: | -------: | --------: |
| `scala.concurrent.stm.ccstm.InTxnImpl`                                |      0 B |   3.7 MB |   +3.7 MB |
| `long[]`                                                              |  14.2 KB |   1.1 MB |   +1.1 MB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$PhilosopherThread` |      0 B |   1.0 MB |   +1.0 MB |
| `scala.concurrent.stm.ccstm.Handle[]`                                 |      0 B |   1.0 MB |   +1.0 MB |
| `java.util.zip.ZipFile$Source`                                        | 446.6 KB |   1.3 MB | +876.2 KB |
| `java.lang.Object[]`                                                  |   2.9 MB |   3.7 MB | +824.6 KB |
| `int[]`                                                               | 106.7 KB | 875.9 KB | +769.2 KB |
| `java.lang.ref.SoftReference`                                         | 605.2 KB |   1.1 MB | +525.8 KB |
| `java.util.jar.JarFile`                                               | 593.3 KB |   1.1 MB | +524.8 KB |
| `java.util.jar.Manifest`                                              | 590.3 KB |   1.1 MB | +521.9 KB |
| `scala.concurrent.stm.skel.CallbackList`                              |      0 B | 417.2 KB | +417.2 KB |
| `scala.Function1[]`                                                   |      0 B | 399.1 KB | +399.1 KB |
| `java.util.jar.Attributes`                                            | 238.4 KB | 448.0 KB | +209.7 KB |
| `java.util.LinkedHashMap`                                             | 338.1 KB | 507.4 KB | +169.3 KB |
| `java.net.URLClassLoader`                                             |  81.0 KB | 243.7 KB | +162.7 KB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$CameraThread`      |      0 B | 157.5 KB | +157.5 KB |
| `java.lang.Class`                                                     |   3.5 MB |   3.6 MB |  +98.0 KB |
| `java.util.concurrent.ConcurrentHashMap`                              | 526.3 KB | 611.6 KB |  +85.3 KB |
| `java.util.concurrent.ConcurrentHashMap$Node[]`                       | 519.6 KB | 604.7 KB |  +85.1 KB |
| `java.util.ArrayList`                                                 |  76.0 KB | 150.9 KB |  +74.9 KB |
| `java.util.concurrent.ConcurrentHashMap$Node`                         | 390.1 KB | 463.0 KB |  +73.0 KB |
| `scala.concurrent.stm.skel.SimpleRandom$`                             |      0 B |  64.5 KB |  +64.5 KB |
| `java.lang.ThreadLocal$ThreadLocalMap`                                |   4.4 KB |  54.6 KB |  +50.2 KB |
| `java.lang.ThreadLocal$ThreadLocalMap$Entry[]`                        |   4.4 KB |  51.5 KB |  +47.1 KB |
| `java.lang.ThreadLocal$ThreadLocalMap$Entry`                          |   4.3 KB |  41.4 KB |  +37.1 KB |

### New Classes

| Class                                                                                            |  r1 |       r2 |  Δ(r1→rN) |
| ------------------------------------------------------------------------------------------------ | --: | -------: | --------: |
| `scala.concurrent.stm.ccstm.InTxnImpl`                                                           | 0 B |   3.7 MB |   +3.7 MB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$PhilosopherThread`                            | 0 B |   1.0 MB |   +1.0 MB |
| `scala.concurrent.stm.ccstm.Handle[]`                                                            | 0 B |   1.0 MB |   +1.0 MB |
| `scala.concurrent.stm.skel.CallbackList`                                                         | 0 B | 417.2 KB | +417.2 KB |
| `scala.Function1[]`                                                                              | 0 B | 399.1 KB | +399.1 KB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$CameraThread`                                 | 0 B | 157.5 KB | +157.5 KB |
| `scala.concurrent.stm.skel.SimpleRandom$`                                                        | 0 B |  64.5 KB |  +64.5 KB |
| `scala.Console$`                                                                                 | 0 B |  24.6 KB |  +24.6 KB |
| `scala.util.DynamicVariable`                                                                     | 0 B |  24.5 KB |  +24.5 KB |
| `java.io.BufferedReader`                                                                         | 0 B |  24.4 KB |  +24.4 KB |
| `java.util.concurrent.atomic.AtomicReferenceArray`                                               | 0 B |  13.2 KB |  +13.2 KB |
| `scala.concurrent.stm.ccstm.TxnLevelImpl`                                                        | 0 B |  13.1 KB |  +13.1 KB |
| `scala.concurrent.stm.ccstm.WakeupManager`                                                       | 0 B |   8.7 KB |   +8.7 KB |
| `java.io.InputStreamReader`                                                                      | 0 B |   8.3 KB |   +8.3 KB |
| `scala.concurrent.stm.ccstm.TxnSlotManager`                                                      | 0 B |   8.3 KB |   +8.3 KB |
| `sun.nio.cs.StreamDecoder`                                                                       | 0 B |   8.3 KB |   +8.3 KB |
| `scala.concurrent.stm.ccstm.RetrySet`                                                            | 0 B |   5.4 KB |   +5.4 KB |
| `java.util.concurrent.atomic.AtomicLongArray`                                                    | 0 B |   4.3 KB |   +4.3 KB |
| `scala.concurrent.stm.ccstm.CCSTMRefs$GenericRef`                                                | 0 B |   4.0 KB |   +4.0 KB |
| `scala.concurrent.stm.ccstm.CCSTMRefs$IntRef`                                                    | 0 B |   3.0 KB |   +3.0 KB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$Fork`                                         | 0 B |   2.4 KB |   +2.4 KB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$PhilosopherThread$$Lambda+0x00007e41c01b5210` | 0 B |   2.4 KB |   +2.4 KB |
| `scopt.OptionDef$$Lambda+0x00007e41c00dcd20`                                                     | 0 B |   2.4 KB |   +2.4 KB |
| `scala.concurrent.stm.ccstm.WakeupManager$EventImpl`                                             | 0 B |   1.9 KB |   +1.9 KB |
| `org.renaissance.scala.stm.RealityShowPhilosophers$`                                             | 0 B |   1.7 KB |   +1.7 KB |

### Removed Classes

| Class                                                        |      r1 |  r2 | Δ(r1→rN) |
| ------------------------------------------------------------ | ------: | --: | -------: |
| `java.util.stream.ReduceOps$3ReducingSink`                   |  5.1 MB | 0 B |  −5.1 MB |
| `java.lang.System`                                           | 19.8 KB | 0 B | −19.8 KB |
| `java.security.Security`                                     | 11.6 KB | 0 B | −11.6 KB |
| `jdk.internal.math.MathUtils`                                |  9.9 KB | 0 B |  −9.9 KB |
| `java.lang.Long$LongCache`                                   |  6.7 KB | 0 B |  −6.7 KB |
| `org.renaissance.jdk.streams.MnemonicsCoderWithStream`       |  6.7 KB | 0 B |  −6.7 KB |
| `java.security.Provider`                                     |  5.0 KB | 0 B |  −5.0 KB |
| `sun.security.util.SecurityProviderConstants`                |  5.0 KB | 0 B |  −5.0 KB |
| `java.lang.Integer$IntegerCache`                             |  4.9 KB | 0 B |  −4.9 KB |
| `java.util.stream.Collectors`                                |  4.2 KB | 0 B |  −4.2 KB |
| `java.time.format.DateTimeFormatterBuilder`                  |  2.9 KB | 0 B |  −2.9 KB |
| `org.renaissance.BenchmarkResult$Validators`                 |  2.5 KB | 0 B |  −2.5 KB |
| `java.lang.management.ManagementFactory$PlatformMBeanFinder` |  2.5 KB | 0 B |  −2.5 KB |
| `scopt.OptionDef$$Lambda+0x00007ff1d40dcd20`                 |  2.4 KB | 0 B |  −2.4 KB |
| `sun.util.locale.LanguageTag`                                |  2.3 KB | 0 B |  −2.3 KB |
| `java.util.stream.ReferencePipeline$3`                       |  2.2 KB | 0 B |  −2.2 KB |
| `scopt.platform$PlatformReadInstances`                       |  2.1 KB | 0 B |  −2.1 KB |
| `jdk.internal.misc.VM`                                       |  2.1 KB | 0 B |  −2.1 KB |
| `sun.security.util.SecurityConstants`                        |  2.0 KB | 0 B |  −2.0 KB |
| `java.lang.Module$ReflectionData`                            |  1.9 KB | 0 B |  −1.9 KB |
| `java.util.stream.ReferencePipeline$7`                       |  1.8 KB | 0 B |  −1.8 KB |
| `java.util.stream.ReferencePipeline$Head`                    |  1.8 KB | 0 B |  −1.8 KB |
| `java.lang.Character$CharacterCache`                         |  1.7 KB | 0 B |  −1.7 KB |
| `org.renaissance.core.Launcher`                              |  1.6 KB | 0 B |  −1.6 KB |
| `sun.launcher.LauncherHelper`                                |  1.5 KB | 0 B |  −1.5 KB |

### New / Grown Leak Suspects

| Suspect                                |  r1 |     r2 | Δ(r1→rN) | New? |
| -------------------------------------- | --: | -----: | -------: | ---- |
| `scala.concurrent.stm.ccstm.InTxnImpl` | 0 B | 2.7 MB |  +2.7 MB | yes  |
| `java.util.zip.ZipFile$Source`         | 0 B | 1.3 MB |  +1.3 MB | yes  |

### Shrunk Leak Suspects

| Suspect                   |     r1 |     r2 | Δ(r1→rN) |
| ------------------------- | -----: | -----: | -------: |
| `scala.runtime.LazyVals$` | 2.5 MB | 2.5 MB |   −112 B |

### Disappeared Leak Suspects

| Suspect            |     r1 |  r2 | Δ(r1→rN) |
| ------------------ | -----: | --: | -------: |
| `java.lang.Thread` | 5.5 MB | 0 B |  −5.5 MB |

